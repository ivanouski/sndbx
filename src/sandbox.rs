use std::collections::HashSet;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

use anyhow::{Context, anyhow, bail};

use crate::docker::{self, IMAGE_LABEL, image_user};
use crate::paths::{expand_path, is_absolute, is_same_file, join, normalize};
use crate::proxy::{self, Proxy};
use crate::settings::{self, Image, SCRATCH_VOLUME_SETTING};
use crate::{Result, paths, print_status, unique};

pub const MOUNT_ROOT: &str = "/workspace";
const HOME_ROOT: &str = "/home";
const ROOT_HOME: &str = "/root";
/// The base of a sandbox's name when it starts in the scratch volume, or in the image's workdir with `--scratch`
const SCRATCH_NAME: &str = "scratch";
/// Between the ports and the protocol in `-p`, like `53/udp`
const PROTOCOL_SEPARATOR: char = '/';
// Passed through from the host, what tools tell the terminal's colors and features by; docker sets TERM itself
const TERMINAL_ENV: [&str; 3] = ["COLORTERM", "TERM_PROGRAM", "TERM_PROGRAM_VERSION"];

pub struct Options {
    pub volumes: Vec<String>,
    pub ports: Vec<String>,
    pub workdir: Option<String>,
    pub keep: bool,
    /// Mounts volumes without a destination at their host path rather than in `MOUNT_ROOT`
    pub host_paths: bool,
    /// Mounts no current directory and starts in the scratch volume, or the image's workdir without one, unless
    /// `workdir` names a volume
    pub scratch: bool,
    /// An absolute `SRC:DST[:OPTS]` mounted in every sandbox
    pub scratch_volume: Option<String>,
    pub docker_args: Vec<String>,
    /// `None` for the open network
    pub proxy: Option<Proxy>,
}

struct Volume {
    source: PathBuf,
    target: String,
    options: Option<String>,
    /// What `-w` takes for a volume in the workspace, at the default target or in `MOUNT_ROOT`; `None` for others
    /// and the scratch volume
    name: Option<String>,
    /// The scratch volume, which is never the default workdir unless `--scratch`
    scratch: bool,
}

impl Volume {
    /// At the default target or in `MOUNT_ROOT`, which keeps the current directory from being mounted and is
    /// where the sandbox starts by default
    fn in_workspace(&self) -> bool {
        self.name.is_some()
    }

    /// What the workdir errors list it as
    fn listed_name(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.target)
    }

    /// Docker's `SRC:DST[:OPTS]`
    fn spec(&self) -> String {
        match &self.options {
            Some(options) => format!("{}:{}:{options}", self.source.display(), self.target),
            None => format!("{}:{}", self.source.display(), self.target),
        }
    }
}

pub struct Sandbox {
    image: Image,
    keep: bool,
    docker_args: Vec<String>,
    volumes: Vec<Volume>,
    ports: Vec<String>,
    /// `None` for the image's own workdir
    workdir: Option<String>,
    proxy: Option<Proxy>,
}

impl Sandbox {
    pub fn new(image: Image, options: Options) -> Result<Self> {
        let mut docker_args = image.docker_args.clone();
        docker_args.extend(options.docker_args);

        let volumes = volumes(
            &options.volumes,
            options.host_paths,
            options.scratch,
            options.scratch_volume.as_deref(),
        )?;
        let workdir = workdir(&volumes, options.workdir.as_deref(), options.scratch)?;

        let ports = ports(&image, &options.ports, options.proxy.is_some())?;

        Ok(Self {
            image,
            keep: options.keep,
            docker_args,
            volumes,
            ports,
            workdir,
            proxy: options.proxy,
        })
    }

    pub fn image(&self) -> &Image {
        &self.image
    }

    /// Expects docker checked and the image built
    pub fn run(&self) -> Result<()> {
        let config_target = self.config_target()?;
        let scratch = self.volumes.iter().find(|volume| volume.scratch);
        if let Some(scratch) = scratch
            && overlaps(&scratch.target, &config_target)
        {
            bail!(
                "{SCRATCH_VOLUME_SETTING} in {} is mounted at {}, which overlaps the config directory at {config_target}",
                settings::path().display(),
                scratch.target
            );
        }
        if self
            .volumes
            .iter()
            .any(|volume| volume.target == config_target)
        {
            bail!("the config directory and a volume are both mounted at {config_target}");
        }
        if let Some(scratch) = scratch {
            std::fs::create_dir_all(&scratch.source)
                .with_context(|| format!("can't create {}", scratch.source.display()))?;
        }
        std::fs::create_dir_all(&self.image.config_dir)?;
        if let Some(proxy) = &self.proxy {
            proxy::ensure(proxy)?;
        }
        let name = self.container_name()?;
        if let Some(name) = &name {
            print_status(&format!("Starting {name}"));
        }
        docker::exec(&self.run_args(&config_target, name.as_deref()))
    }

    /// After the host directory mounted at the workdir, or `SCRATCH_NAME` in the scratch volume or the image's
    /// workdir, so it's easy to exec into; `None` leaves the name to docker, or to `--name` in the docker args
    fn container_name(&self) -> Result<Option<String>> {
        if has_name_arg(&self.docker_args) {
            return Ok(None);
        }
        let base = match &self.workdir {
            None => Some(SCRATCH_NAME.to_string()),
            Some(workdir) => self
                .volumes
                .iter()
                .find(|volume| volume.target == *workdir)
                .and_then(|volume| {
                    if volume.scratch {
                        return Some(SCRATCH_NAME.to_string());
                    }
                    container_base(&volume.source.file_name()?.to_string_lossy())
                }),
        };
        let Some(base) = base else {
            return Ok(None);
        };
        // Even when the proxy is off, so a sandbox can't pass for it once it's on
        let mut taken: HashSet<String> = docker::container_names()?.into_iter().collect();
        taken.insert(proxy::CONTAINER.to_string());
        Ok(Some(free_name(&base, &taken)))
    }

    fn run_args(&self, config_target: &str, name: Option<&str>) -> Vec<String> {
        let mut args = vec!["run".to_string()];
        if !self.keep {
            args.push("--rm".to_string());
        }
        args.extend([
            "-it".to_string(),
            format!("--label={IMAGE_LABEL}={}", self.image.name),
        ]);
        if let Some(name) = name {
            args.push(format!("--name={name}"));
        }
        if let Some(workdir) = &self.workdir {
            args.push(format!("--workdir={workdir}"));
        }
        for volume in self.volume_specs(config_target) {
            args.extend(["-v".to_string(), volume]);
        }
        for port in &self.ports {
            args.extend(["-p".to_string(), port.clone()]);
        }
        // Before the docker args, so those can override the variables
        args.extend(TERMINAL_ENV.map(|variable| format!("--env={variable}")));
        if self.proxy.is_some() {
            args.extend(proxy::run_args());
        }
        args.extend(self.docker_args.iter().cloned());
        args.push(self.image.tag.clone());
        args
    }

    fn volume_specs(&self, config_target: &str) -> Vec<String> {
        let mut specs: Vec<String> = self.volumes.iter().map(Volume::spec).collect();
        specs.push(format!(
            "{}:{config_target}",
            self.image.config_dir.display()
        ));
        specs
    }

    /// Normalized like volume targets; absolute ones directly, else in the home of the configured or the image's
    /// user; fails if that's needed and the image doesn't exist
    fn config_target(&self) -> Result<String> {
        if is_absolute(&self.image.config_target) {
            return Ok(container_path(&self.image.config_target));
        }
        let Some(image_user) = image_user(&self.image.tag) else {
            bail!("docker image '{}' does not exist", self.image.tag);
        };
        let user = self.image.user.as_deref().unwrap_or(&image_user);
        let Some(home) = home(user) else {
            bail!(
                "can't tell the home of user '{user}' that image '{}' runs as, set user to its name in {}",
                self.image.name,
                settings::path().display()
            );
        };
        Ok(container_path(&join(&[&home, &self.image.config_target])))
    }
}

/// The directory volume the sandbox starts in: the one at `name` if it's absolute, else the one in the workspace
/// it names, or the default; with `scratch`, the scratch volume by default, or `None` for the image's own workdir
/// without one
fn workdir(volumes: &[Volume], name: Option<&str>, scratch: bool) -> Result<Option<String>> {
    let directories = directory_volumes(volumes);
    let default = if scratch {
        volumes
            .iter()
            .find(|volume| volume.scratch)
            .map(|volume| volume.target.clone())
    } else {
        let Some(volume) = default_workdir(&directories) else {
            bail!("no directory volume to start in");
        };
        Some(volume.target.clone())
    };
    let Some(name) = name else {
        return Ok(default);
    };

    let absolute = is_absolute(name).then(|| container_path(name));
    // An absolute one is shown by its name when it's in the workspace
    let wanted = absolute.as_deref().map_or(name, workdir_name);
    // Targets are unique, so only a relative name can match more than one volume
    let matches: Vec<&Volume> = directories
        .iter()
        .copied()
        .filter(|volume| match &absolute {
            Some(target) => volume.target == *target,
            None => volume.name.as_deref() == Some(name),
        })
        .collect();
    match matches.as_slice() {
        [volume] => Ok(Some(volume.target.clone())),
        [] if directories.is_empty() => {
            bail!("workdir '{wanted}' is not a directory volume, and there are none")
        }
        [] => {
            let names: Vec<&str> = directories
                .iter()
                .map(|volume| volume.listed_name())
                .collect();
            bail!(
                "workdir '{wanted}' is not a directory volume, expected one of: {}",
                names.join(", ")
            )
        }
        several => {
            let targets: Vec<&str> = several
                .iter()
                .map(|volume| volume.target.as_str())
                .collect();
            bail!(
                "workdir '{wanted}' names more than one volume, use its path: {}",
                targets.join(", ")
            )
        }
    }
}

/// Normalized and deduplicated; a proxied sandbox can't publish any
fn ports(image: &Image, extra: &[String], proxied: bool) -> Result<Vec<String>> {
    let ports = unique(
        image
            .ports
            .iter()
            .chain(extra)
            .map(|port| normalize_port(port))
            .collect::<Result<Vec<_>>>()?,
    );
    if proxied && !ports.is_empty() {
        let publisher = if image.ports.is_empty() {
            "-p publishes ports".to_string()
        } else {
            format!("image '{}' publishes ports", image.name)
        };
        bail!(
            "{publisher}, which a sandbox behind the proxy can't, set proxy: false for image '{}' in {}",
            image.name,
            settings::path().display()
        );
    }
    Ok(ports)
}

/// Docker's `--name NAME` or `--name=NAME`
fn has_name_arg(docker_args: &[String]) -> bool {
    docker_args
        .iter()
        .any(|arg| arg == "--name" || arg.starts_with("--name="))
}

/// Fits docker's `[a-zA-Z0-9][a-zA-Z0-9_.-]*` without the `.`, so a name can't pass for a host behind the proxy,
/// each run of other characters between fitting ones a `-`; `None` if nothing fits
fn container_base(dir_name: &str) -> Option<String> {
    let is_name_char = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    let base = dir_name
        .split(|c| !is_name_char(c))
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    let base = base.trim_start_matches(['_', '-']);
    (!base.is_empty()).then(|| base.to_string())
}

/// `base`, or the lowest free `base-N`; docker wants two characters at least, so `a` starts at `a-1`
fn free_name(base: &str, taken: &HashSet<String>) -> String {
    if base.len() > 1 && !taken.contains(base) {
        return base.to_string();
    }
    let mut n = 1;
    loop {
        let name = format!("{base}-{n}");
        if !taken.contains(&name) {
            return name;
        }
        n += 1;
    }
}

/// `user` is like docker's `--user`; `None` for a uid
fn home(user: &str) -> Option<String> {
    match user.split_once(':').map_or(user, |(name, _group)| name) {
        // Empty is docker's default
        "" | "root" | "0" => Some(ROOT_HOME.to_string()),
        uid if is_digits(uid) => None,
        name => Some(join(&[HOME_ROOT, name])),
    }
}

/// With the scratch volume, whose source `run` creates when it's missing
fn directory_volumes(volumes: &[Volume]) -> Vec<&Volume> {
    volumes
        .iter()
        .filter(|volume| volume.scratch || volume.source.is_dir())
        .collect()
}

/// The last volume in the workspace, or the last one anywhere, but the scratch volume; `None` when there are none
fn default_workdir<'a>(volumes: &[&'a Volume]) -> Option<&'a Volume> {
    let candidates: Vec<&Volume> = volumes
        .iter()
        .copied()
        .filter(|volume| !volume.scratch)
        .collect();
    candidates
        .iter()
        .rev()
        .find(|volume| volume.in_workspace())
        .or(candidates.last())
        .copied()
}

/// With the current directory first unless `scratch` or a volume is in the workspace, then the scratch volume
fn volumes(
    specs: &[String],
    host_paths: bool,
    scratch: bool,
    scratch_volume: Option<&str>,
) -> Result<Vec<Volume>> {
    let mut volumes = specs
        .iter()
        .map(|spec| parse_volume(spec, host_paths))
        .collect::<Result<Vec<_>>>()?;
    if let Some(spec) = scratch_volume {
        volumes.insert(0, parse_scratch_volume(spec)?);
    }
    if !scratch && !volumes.iter().any(Volume::in_workspace) {
        let current = paths::current_dir();
        if is_refused(&current) {
            bail!(
                "refusing to mount {}, run with --scratch to mount no current directory",
                current.display()
            );
        }
        volumes.insert(0, parse_volume(&current.to_string_lossy(), host_paths)?);
    }

    let scratch = volumes.iter().find(|volume| volume.scratch);
    let mut targets = HashSet::new();
    for volume in &volumes {
        if targets.insert(&volume.target) {
            continue;
        }
        if let Some(scratch) = scratch
            && scratch.target == volume.target
        {
            bail!(
                "{SCRATCH_VOLUME_SETTING} in {} and another volume are both mounted at {}",
                settings::path().display(),
                volume.target
            );
        }
        bail!("more than one volume is mounted at {}", volume.target);
    }
    if let Some(scratch) = scratch
        && let Some(other) = volumes
            .iter()
            .find(|volume| !volume.scratch && overlaps(&scratch.target, &volume.target))
    {
        bail!(
            "{SCRATCH_VOLUME_SETTING} in {} is mounted at {}, which overlaps the volume at {}",
            settings::path().display(),
            scratch.target,
            other.target
        );
    }

    Ok(volumes)
}

/// Whether one target holds the other, which leaves an empty mount point in the outer one's host directory
fn overlaps(first: &str, second: &str) -> bool {
    Path::new(first).starts_with(second) || Path::new(second).starts_with(first)
}

/// An absolute `SRC:DST[:OPTS]` from the settings; `run` creates SRC when it's missing
fn parse_scratch_volume(spec: &str) -> Result<Volume> {
    // The settings checked the form
    let mut parts = spec.splitn(3, ':');
    let source = PathBuf::from(parts.next().unwrap_or_default());
    let target = container_path(parts.next().unwrap_or_default());
    if is_refused(&source) {
        bail!(
            "refusing to mount {}, set {SCRATCH_VOLUME_SETTING} in {} to another directory",
            source.display(),
            settings::path().display()
        );
    }
    if source.exists() && !source.is_dir() {
        bail!(
            "{} is not a directory, set {SCRATCH_VOLUME_SETTING} in {} to one",
            source.display(),
            settings::path().display()
        );
    }
    Ok(Volume {
        source,
        target,
        options: parts.next().map(ToString::to_string),
        name: None,
        scratch: true,
    })
}

/// Like docker's `-v SRC[:DST[:OPTS]]`, but SRC is a host path and DST defaults to `MOUNT_ROOT/<basename>`, or to SRC
/// with `host_paths`
fn parse_volume(spec: &str, host_paths: bool) -> Result<Volume> {
    let parts: Vec<&str> = spec.split(':').collect();
    if parts.len() > 3 || parts.iter().any(|part| part.is_empty()) {
        bail!("invalid volume '{spec}', expected SRC[:DST[:OPTS]]");
    }

    let source = expand_path(parts[0], None);
    if !source.exists() {
        bail!("{} does not exist", source.display());
    }
    if is_refused(&source) {
        bail!("refusing to mount {}", source.display());
    }

    let (target, name) = if let Some(target) = parts.get(1) {
        if !is_absolute(target) {
            bail!("invalid volume '{spec}', DST must be an absolute path");
        }
        let target = container_path(target);
        let name = is_in_workspace(&target).then(|| workdir_name(&target).to_string());
        (target, name)
    } else {
        if !source.is_dir() {
            bail!("{} is not a directory", source.display());
        }
        // The root is refused above
        let name = source
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let target = if host_paths {
            container_path(&source.to_string_lossy())
        } else {
            mount_target(&name)
        };
        (target, Some(name))
    };

    Ok(Volume {
        source,
        target,
        options: parts.get(2).map(ToString::to_string),
        name,
        scratch: false,
    })
}

/// The home or the root, which hold too much to hand an agent
fn is_refused(source: &Path) -> bool {
    [&paths::home(), Path::new("/")]
        .iter()
        .any(|dir| is_same_file(dir, source))
}

fn workdir_name(target: &str) -> &str {
    target
        .strip_prefix(&format!("{MOUNT_ROOT}/"))
        .unwrap_or(target)
}

fn is_in_workspace(target: &str) -> bool {
    Path::new(target).starts_with(MOUNT_ROOT)
}

/// Docker's `-p` syntax, `[HOST_IP:]HOST:CONTAINER[/PROTOCOL]`, where `PORT` means `PORT:PORT`
fn normalize_port(spec: &str) -> Result<String> {
    let invalid = || anyhow!("invalid port '{spec}', expected PORT or HOST:CONTAINER");

    let (numbers, protocol) = match spec.split_once(PROTOCOL_SEPARATOR) {
        None => (spec, None),
        Some((numbers, protocol @ ("tcp" | "udp"))) => (numbers, Some(protocol)),
        Some(_) => return Err(invalid()),
    };

    let fields: Vec<&str> = numbers.split(':').collect();
    let valid = match fields.as_slice() {
        [port] => is_digits(port),
        // HOST_IP:CONTAINER when the first has dots
        [ip, port] if ip.contains('.') => is_ipv4(ip) && is_digits(port),
        [host, container] => is_digits(host) && is_digits(container),
        [ip, host, container] => is_ipv4(ip) && is_digits(host) && is_digits(container),
        _ => false,
    };
    if !valid {
        return Err(invalid());
    }

    Ok(match (fields.as_slice(), protocol) {
        ([port], Some(protocol)) => format!("{port}:{port}/{protocol}"),
        ([port], None) => format!("{port}:{port}"),
        _ => spec.to_string(),
    })
}

fn is_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

fn is_ipv4(text: &str) -> bool {
    text.parse::<Ipv4Addr>().is_ok()
}

fn mount_target(name: &str) -> String {
    join(&[MOUNT_ROOT, name])
}

fn container_path(path: &str) -> String {
    normalize(Path::new(path)).to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests;
