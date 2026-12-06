//! Docker sandbox (§7.1).
//!
//! Everything an agent submits is untrusted: `build.rs` and proc-macros run
//! arbitrary code during a plain `cargo check`. The container therefore drops
//! all capabilities, gets a read-only root filesystem, hard memory/CPU/pid
//! caps, a hard timeout, and no route to the internet except the allowlisted
//! egress proxy.
//!
//! Note that holding the Docker socket is equivalent to root on this host, so
//! a worker machine must be dedicated to compilation and nothing else.

use anyhow::{anyhow, Context, Result};
use bollard::models::{ContainerCreateBody, HostConfig, NetworkCreateRequest, VolumeCreateRequest};
use bollard::auth::DockerCredentials;
use bollard::query_parameters::{
    BuildImageOptions, CreateContainerOptions, CreateImageOptions, InspectNetworkOptions,
    KillContainerOptions, ListContainersOptions, ListImagesOptions, ListVolumesOptions, LogsOptions,
    PushImageOptions, RemoveContainerOptions, RemoveVolumeOptions, StartContainerOptions,
    TagImageOptions, WaitContainerOptions,
};
use bollard::Docker;
use futures::StreamExt;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Label prefix on every object we create, so crash recovery and GC can find
/// our leftovers without touching anything else on the host (§8.1).
pub const LABEL_OWNER: &str = "rc.owner";
pub const LABEL_TASK: &str = "rc.task";
pub const LABEL_WORKTREE: &str = "rc.worktree";
pub const LABEL_PROJECT: &str = "rc.project";
pub const OWNER_VALUE: &str = "remote-compile";

/// The internal bridge build containers attach to. Docker adds no default
/// route out of an `internal` network, so the host gateway — where our
/// allowlist proxy listens — is the only reachable address.
pub const EGRESS_NETWORK: &str = "rc-egress";

/// Where the reconstructed workspace is mounted inside the container. The
/// build's working directory is derived from this plus the profile's
/// sub-project `path`; see `Sandbox::run`.
pub const WORKSPACE_MOUNT: &str = "/work";

pub struct Sandbox {
    docker: Docker,
}

#[derive(Debug, Clone)]
pub enum Network {
    /// Fully offline: registry caches already hold everything.
    None,
    /// Reachable only through the allowlist proxy at this address.
    Egress { proxy: String },
}

#[derive(Debug, Clone)]
pub struct RunSpec {
    pub name: String,
    pub image: String,
    pub command: String,
    pub workspace: PathBuf,
    pub env: Vec<String>,
    /// (volume name, container path)
    pub volumes: Vec<(String, String)>,
    /// (host path, container path, read-only)
    pub binds: Vec<(PathBuf, String, bool)>,
    pub workdir: String,
    pub timeout_secs: u32,
    pub memory_mb: u64,
    pub cpus: f64,
    pub pids_limit: i64,
    pub network: Network,
    pub labels: HashMap<String, String>,
    /// Latest-value channel for unit progress; log collection never waits on it.
    pub progress: Option<tokio::sync::watch::Sender<rc_core::progress::UnitProgress>>,
}

/// `uid:gid` the build runs as — this process's own.
///
/// The build shares a bind-mounted workspace with the worker across tasks, and
/// §7.3 makes the worker responsible for deleting anything the manifest does
/// not list. A build running as container-root leaves root-owned directories
/// behind (rc-server's own `build.rs` writes `web/dist/` during a plain
/// `cargo check`), and an unprivileged worker can neither chmod nor empty
/// those — the next task on that worktree dies in `apply_deletions`.
///
/// Matching uids fixes that whole class, and dropping root inside the sandbox
/// is worth having on its own (§7.1). The cost is that an environment image
/// must keep its `/rc` mount points writable by an arbitrary uid; the reference
/// Dockerfile does.
pub fn build_user() -> String {
    // Safe: getuid/getgid cannot fail and touch no shared state.
    unsafe { format!("{}:{}", libc::getuid(), libc::getgid()) }
}

#[derive(Debug, Default)]
pub struct RunOutput {
    pub exit_code: i32,
    pub timed_out: bool,
    /// Kept separate: cargo's machine-readable diagnostics go to stdout while
    /// human output goes to stderr (§10.2). Merging them breaks JSON parsing.
    pub stdout: String,
    pub stderr: String,
    /// Docker-level execution evidence, collected by inspect before the
    /// container is removed. Feeds the evidence-backed classifier.
    pub exec: rc_core::pb::ExecEvidence,
    /// Units observed from Compiling/Checking lines during the stream.
    pub units_seen: u32,
    pub current_unit: String,
}

impl RunOutput {
    /// Combined view for classification and the stored log.
    pub fn combined(&self) -> String {
        format!("{}\n{}", self.stderr, self.stdout)
    }
}

impl Sandbox {
    pub fn connect() -> Result<Self> {
        let docker = Docker::connect_with_local_defaults()
            .context("connect to the docker daemon (is it running, and is this user in the docker group?)")?;
        Ok(Sandbox { docker })
    }

    pub async fn ping(&self) -> Result<String> {
        let v = self.docker.version().await?;
        Ok(v.version.unwrap_or_else(|| "unknown".into()))
    }

    /// Container/volume labels we stamp on everything.
    pub fn base_labels() -> HashMap<String, String> {
        HashMap::from([(LABEL_OWNER.to_string(), OWNER_VALUE.to_string())])
    }

    /// Make `image` available locally and return the reference that actually
    /// resolves — which is not always the one we were handed.
    ///
    /// An environment built on a worker rather than pulled from a registry has
    /// no repo digest, so the control plane pins it by image id instead and
    /// hands back a `repo@sha256:<id>` that no registry can serve. The id alone
    /// resolves locally and is just as immutable a handle (§8.3), so try it
    /// before reaching for the network.
    pub async fn ensure_image(&self, image: &str) -> Result<String> {
        if let Some(local) = self.resolve_local(image).await {
            return Ok(local);
        }
        tracing::info!(%image, "pulling image");
        let (from_image, tag) = split_repo_tag(image);
        let credentials = registry_credentials_for(from_image);
        let mut stream = self.docker.create_image(
            Some(CreateImageOptions {
                from_image: Some(from_image.to_string()),
                tag: tag.map(|t| t.to_string()),
                ..Default::default()
            }),
            None,
            credentials,
        );
        while let Some(item) = stream.next().await {
            item.with_context(|| format!("pull {image}"))?;
        }
        Ok(image.to_string())
    }

    /// Every form a task's image ref could take for an image held here: the id,
    /// each `repo:tag`, and `repo@<id>` — the last is how a locally built env
    /// image is pinned (§5.1), since it has no registry digest.
    pub async fn local_image_refs(&self) -> Result<Vec<String>> {
        let images = self
            .docker
            .list_images(Some(ListImagesOptions { all: false, ..Default::default() }))
            .await
            .context("list images")?;
        let mut out = Vec::new();
        for img in images {
            out.push(img.id.clone());
            for tag in &img.repo_tags {
                if tag.starts_with("<none>") {
                    continue;
                }
                out.push(tag.clone());
                out.push(format!("{}@{}", repo_of(tag), img.id));
            }
        }
        out.sort();
        out.dedup();
        Ok(out)
    }

    /// Resolve `image` only if it is already on this host — never reaches the network.
    pub async fn resolve_local(&self, image: &str) -> Option<String> {
        if self.docker.inspect_image(image).await.is_ok() {
            return Some(image.to_string());
        }
        if let Some((_, id)) = image.split_once('@') {
            if self.docker.inspect_image(id).await.is_ok() {
                return Some(id.to_string());
            }
        }
        None
    }

    /// Image id (`sha256:…`) for a local name or id.
    pub async fn image_id_of(&self, image: &str) -> Result<String> {
        let info = self
            .docker
            .inspect_image(image)
            .await
            .with_context(|| format!("inspect {image}"))?;
        info.id
            .ok_or_else(|| anyhow!("image {image} has no id"))
    }

    /// Tag `source` (id or name) as `repo:tag`.
    pub async fn tag_image(&self, source: &str, repo: &str, tag: &str) -> Result<()> {
        self.docker
            .tag_image(
                source,
                Some(TagImageOptions {
                    repo: Some(repo.to_string()),
                    tag: Some(tag.to_string()),
                }),
            )
            .await
            .with_context(|| format!("tag {source} as {repo}:{tag}"))
    }

    /// Push `image` (must already be tagged for the remote registry).
    ///
    /// Auth is taken from the worker host's docker config (`~/.docker/config.json`
    /// or `$DOCKER_CONFIG/config.json`); the control plane never sees credentials.
    pub async fn push_image(&self, image: &str) -> Result<()> {
        let (repo, tag) = split_repo_tag(image);
        let credentials = registry_credentials_for(repo);
        tracing::info!(%image, "pushing image");
        let mut stream = self.docker.push_image(
            repo,
            Some(PushImageOptions {
                tag: tag.map(|t| t.to_string()),
                platform: None,
            }),
            credentials,
        );
        while let Some(item) = stream.next().await {
            item.with_context(|| format!("push {image}"))?;
        }
        Ok(())
    }

    /// Pull `remote`, then optionally apply `also_tag` (full `repo:tag`).
    pub async fn pull_and_tag(&self, remote: &str, also_tag: Option<&str>) -> Result<String> {
        let resolved = self.ensure_image(remote).await?;
        if let Some(full) = also_tag.filter(|s| !s.is_empty() && *s != remote) {
            let (repo, tag) = split_repo_tag(full);
            let tag = tag.unwrap_or("latest");
            self.tag_image(&resolved, repo, tag).await?;
        }
        Ok(resolved)
    }

    /// Always contact the registry (even if a local tag already exists).
    pub async fn force_pull(&self, image: &str) -> Result<String> {
        tracing::info!(%image, "force-pulling image");
        let (from_image, tag) = split_repo_tag(image);
        let credentials = registry_credentials_for(from_image);
        let mut stream = self.docker.create_image(
            Some(CreateImageOptions {
                from_image: Some(from_image.to_string()),
                tag: tag.map(|t| t.to_string()),
                ..Default::default()
            }),
            None,
            credentials,
        );
        while let Some(item) = stream.next().await {
            item.with_context(|| format!("pull {image}"))?;
        }
        // Prefer the image id after pull so subsequent tags bind the right bytes.
        self.image_id_of(image).await.or_else(|_| Ok(image.to_string()))
    }

    /// Ensure a named cache volume exists.
    ///
    /// Returns `true` when this call created it. dockerd hands a fresh volume
    /// over as `root:root 0755`, so a volume it just made still has to be made
    /// writable before a build can write its cache into it.
    ///
    /// Two tasks on the same fresh project/worktree can race here; the loser
    /// gets `AlreadyExists`, which is the state it wanted anyway.
    pub async fn ensure_volume(&self, name: &str, labels: HashMap<String, String>) -> Result<bool> {
        if self.docker.inspect_volume(name).await.is_ok() {
            return Ok(false);
        }
        match self
            .docker
            .create_volume(VolumeCreateRequest {
                name: Some(name.to_string()),
                labels: Some(labels),
                ..Default::default()
            })
            .await
        {
            Ok(_) => Ok(true),
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 409, ..
            }) => Ok(false),
            Err(e) => Err(e).with_context(|| format!("create volume {name}")),
        }
    }

    /// Make a cache volume writable by the build user.
    ///
    /// A named volume mounted on `/rc/cargo` (or `/rc/target`, `/rc/rustup`)
    /// replaces the image's directory with the volume's own root, which dockerd
    /// created as `root:root 0755` — the `chmod 0777` in `Dockerfile.rust-env`
    /// never applies to it. The first build of a project then dies in cargo with
    /// `failed to write cache, path: /rc/cargo/registry/... Permission denied`,
    /// which the control plane can only classify as infra and retry elsewhere,
    /// where the same thing happens again (2026-12-06, iMac worker: every new
    /// project failed its first build).
    ///
    /// The build deliberately does not run as root, so one short-lived container
    /// does: root, all capabilities dropped, no network, read-only root
    /// filesystem, and nothing mounted but the volume in question.
    pub async fn make_volume_writable(&self, image: &str, name: &str, path: &str) -> Result<()> {
        let config = ContainerCreateBody {
            image: Some(image.to_string()),
            // Exec form, never a shell: `path` comes from the profile's cache
            // mounts, and an argument list cannot be tricked into running
            // something else inside a container that is deliberately root.
            cmd: Some(vec![
                "chmod".into(),
                "0777".into(),
                path.to_string(),
            ]),
            user: Some("0:0".to_string()),
            working_dir: Some("/".to_string()),
            host_config: Some(HostConfig {
                binds: Some(vec![format!("{name}:{path}")]),
                network_mode: Some("none".to_string()),
                cap_drop: Some(vec!["ALL".to_string()]),
                readonly_rootfs: Some(true),
                ..Default::default()
            }),
            labels: Some(Self::base_labels()),
            ..Default::default()
        };
        let created = self
            .docker
            .create_container(None::<CreateContainerOptions>, config)
            .await
            .context("create the volume permission fixup container")?;
        let id = created.id;
        let result = async {
            self.docker
                .start_container(&id, None::<StartContainerOptions>)
                .await
                .context("start the volume permission fixup container")?;
            let mut wait = self.docker.wait_container(&id, None::<WaitContainerOptions>);
            let code = match wait.next().await {
                Some(Ok(res)) => res.status_code as i32,
                Some(Err(bollard::errors::Error::DockerContainerWaitError { code, .. })) => code as i32,
                Some(Err(e)) => return Err(e).context("wait for the volume permission fixup container"),
                None => 0,
            };
            anyhow::ensure!(code == 0, "chmod 0777 {path} exited with {code}");
            Ok(())
        }
        .await;
        // The container pins the volume; never leak it, even on failure.
        if let Err(e) = self
            .docker
            .remove_container(
                &id,
                Some(RemoveContainerOptions {
                    force: true,
                    v: false,
                    ..Default::default()
                }),
            )
            .await
        {
            tracing::warn!(container = %id, error = %e, "failed to remove the volume fixup container");
        }
        result
    }

    /// Create the internal egress network if absent and return its gateway
    /// address — where the allowlist proxy must listen.
    pub async fn ensure_egress_network(&self) -> Result<String> {
        if self
            .docker
            .inspect_network(EGRESS_NETWORK, None::<InspectNetworkOptions>)
            .await
            .is_err()
        {
            self.docker
                .create_network(NetworkCreateRequest {
                    name: EGRESS_NETWORK.to_string(),
                    // No NAT out of this network: only the gateway is
                    // reachable, and that is the proxy.
                    internal: Some(true),
                    labels: Some(Self::base_labels()),
                    ..Default::default()
                })
                .await
                .context("create the rc-egress network")?;
        }
        let net = self
            .docker
            .inspect_network(EGRESS_NETWORK, None::<InspectNetworkOptions>)
            .await?;
        let gateway = net
            .ipam
            .and_then(|i| i.config)
            .and_then(|c| c.into_iter().find_map(|cfg| cfg.gateway))
            .ok_or_else(|| anyhow!("rc-egress network has no gateway address"))?;
        Ok(gateway)
    }

    pub async fn run(&self, spec: &RunSpec) -> Result<RunOutput> {
        let mut labels = Self::base_labels();
        labels.extend(spec.labels.clone());

        // The workspace is the tree named by the manifest, so it mounts at the
        // workspace root — never at `spec.workdir`. Mounting it at the workdir
        // aliased the repository root onto the sub-project's pathname, so
        // `path = "crates/backend"` compiled the whole workspace from a
        // directory that merely *looked* like the sub-project, and the real one
        // sat at `/work/crates/backend/crates/backend`. `workdir` selects where
        // the command runs inside that tree; it does not decide the mount.
        let mut binds: Vec<String> = vec![format!(
            "{}:{}",
            spec.workspace.to_string_lossy(),
            WORKSPACE_MOUNT
        )];
        for (name, path) in &spec.volumes {
            binds.push(format!("{name}:{path}"));
        }
        for (host, container, ro) in &spec.binds {
            binds.push(format!(
                "{}:{}{}",
                host.to_string_lossy(),
                container,
                if *ro { ":ro" } else { "" }
            ));
        }

        let mut env = spec.env.clone();
        let network_mode = match &spec.network {
            Network::None => "none".to_string(),
            Network::Egress { proxy } => {
                for key in ["http_proxy", "https_proxy", "HTTP_PROXY", "HTTPS_PROXY"] {
                    env.push(format!("{key}={proxy}"));
                }
                // Loopback must not go through the proxy or cargo's own
                // subprocesses stall.
                env.push("no_proxy=localhost,127.0.0.1".to_string());
                EGRESS_NETWORK.to_string()
            }
        };

        let host_config = HostConfig {
            network_mode: Some(network_mode),
            binds: Some(binds),
            cap_drop: Some(vec!["ALL".to_string()]),
            // A read-only root plus writable mounts means a build script can
            // only dirty places we already intend to throw away.
            readonly_rootfs: Some(true),
            tmpfs: Some(HashMap::from([
                ("/tmp".to_string(), "rw,nosuid,nodev,exec,size=4g".to_string()),
                ("/rc/home".to_string(), "rw,nosuid,nodev,size=1g".to_string()),
            ])),
            memory: Some((spec.memory_mb * 1024 * 1024) as i64),
            nano_cpus: Some((spec.cpus * 1e9) as i64),
            // Without this a fork bomb in build.rs takes down the worker.
            pids_limit: Some(spec.pids_limit),
            security_opt: Some(vec!["no-new-privileges".to_string()]),
            auto_remove: Some(false),
            ..Default::default()
        };

        let config = ContainerCreateBody {
            image: Some(spec.image.clone()),
            // `-c`, never `-lc`: a login shell sources /etc/profile, which on
            // Debian resets PATH and drops everything the image put on it —
            // including /usr/local/cargo/bin, so every command becomes
            // `cargo: not found`. Docker already gives the container the
            // image's environment.
            cmd: Some(vec!["/bin/sh".into(), "-c".into(), spec.command.clone()]),
            user: Some(build_user()),
            env: Some(env),
            working_dir: Some(spec.workdir.clone()),
            labels: Some(labels),
            host_config: Some(host_config),
            attach_stdout: Some(true),
            attach_stderr: Some(true),
            ..Default::default()
        };

        let created = self
            .docker
            .create_container(
                Some(CreateContainerOptions {
                    name: Some(spec.name.clone()),
                    ..Default::default()
                }),
                config,
            )
            .await
            .with_context(|| format!("create container for {}", spec.name))?;
        let id = created.id;

        let mut result = self.run_created(&id, spec).await;
        // Inspect *before* remove: OOMKilled and exit signal live only while
        // the container still exists. Classification needs this evidence.
        if let Ok(out) = result.as_mut() {
            let timed_out = out.timed_out;
            out.exec = self.inspect_exec_evidence(&id, timed_out).await;
        }
        // Always clean up, even when the run failed: a leaked container pins
        // its volumes and the workspace bind.
        if let Err(e) = self
            .docker
            .remove_container(
                &id,
                Some(RemoveContainerOptions {
                    force: true,
                    v: false,
                    ..Default::default()
                }),
            )
            .await
        {
            tracing::warn!(container = %id, error = %e, "failed to remove container");
        }
        result
    }

    /// Read OOMKilled / exit signal. `worker_killed` is set when *we* timed
    /// out the container — not when the kernel did.
    async fn inspect_exec_evidence(&self, id: &str, worker_timed_out: bool) -> rc_core::pb::ExecEvidence {
        let mut exec = rc_core::pb::ExecEvidence {
            worker_killed: worker_timed_out,
            ..Default::default()
        };
        match self.docker.inspect_container(id, None).await {
            Ok(info) => {
                if let Some(state) = info.state {
                    exec.oom_killed = state.oom_killed.unwrap_or(false);
                    // ExitCode is often signal+128 when killed by signal.
                    if let Some(code) = state.exit_code {
                        if (129..=159).contains(&code) {
                            exec.term_signal = (code - 128) as i32;
                        }
                    }
                }
            }
            Err(e) => {
                tracing::warn!(container = %id, error = %e, "inspect for exec evidence failed");
            }
        }
        exec
    }

    async fn run_created(&self, id: &str, spec: &RunSpec) -> Result<RunOutput> {
        self.docker
            .start_container(id, None::<StartContainerOptions>)
            .await
            .with_context(|| format!("start container {id}"))?;

        let mut logs = self.docker.logs(
            id,
            Some(LogsOptions {
                stdout: true,
                stderr: true,
                follow: true,
                ..Default::default()
            }),
        );
        let mut out = RunOutput::default();
        let deadline = std::time::Duration::from_secs(spec.timeout_secs.max(1) as u64);
        let started = std::time::Instant::now();
        let mut unit = rc_core::progress::UnitProgress::default();
        // Incomplete line buffer so Compiling lines split across chunks still match.
        let mut line_buf = String::new();

        let collect = async {
            while let Some(chunk) = logs.next().await {
                let piece = match chunk {
                    Ok(bollard::container::LogOutput::StdOut { message }) => {
                        let s = String::from_utf8_lossy(&message).into_owned();
                        out.stdout.push_str(&s);
                        s
                    }
                    Ok(bollard::container::LogOutput::StdErr { message }) => {
                        let s = String::from_utf8_lossy(&message).into_owned();
                        out.stderr.push_str(&s);
                        s
                    }
                    Ok(other) => {
                        let s = other.to_string();
                        out.stdout.push_str(&s);
                        s
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "log stream error");
                        break;
                    }
                };
                line_buf.push_str(&piece);
                while let Some(pos) = line_buf.find('\n') {
                    let line = line_buf[..pos].to_string();
                    line_buf.drain(..=pos);
                    if rc_core::progress::observe_line(&mut unit, &line) {
                        out.units_seen = unit.units_seen;
                        out.current_unit = unit.current_unit.clone();
                        if let Some(tx) = &spec.progress {
                            let _ = tx.send(unit.clone());
                        }
                    }
                }
            }
        };

        if tokio::time::timeout(deadline, collect).await.is_err() {
            out.timed_out = true;
            out.exec.worker_killed = true;
            let _ = self
                .docker
                .kill_container(id, None::<KillContainerOptions>)
                .await;
            out.exit_code = 137;
            out.stderr.push_str(&format!(
                "\n[rc-worker] hard timeout after {}s — killed (§7.1)\n",
                spec.timeout_secs
            ));
            return Ok(out);
        }

        let remaining = deadline.saturating_sub(started.elapsed());
        let mut wait = self.docker.wait_container(id, None::<WaitContainerOptions>);
        match tokio::time::timeout(remaining.max(std::time::Duration::from_secs(1)), wait.next()).await {
            Ok(Some(Ok(res))) => out.exit_code = res.status_code as i32,
            Ok(Some(Err(e))) => {
                // A non-zero exit arrives here as an error variant on some
                // daemon versions; treat it as the exit status it is.
                if let bollard::errors::Error::DockerContainerWaitError { code, .. } = &e {
                    out.exit_code = *code as i32;
                } else {
                    return Err(e).context("wait for container");
                }
            }
            Ok(None) => out.exit_code = 0,
            Err(_) => {
                out.timed_out = true;
                out.exec.worker_killed = true;
                out.exit_code = 137;
                let _ = self
                    .docker
                    .kill_container(id, None::<KillContainerOptions>)
                    .await;
            }
        }
        Ok(out)
    }

    /// Build an agent-submitted Dockerfile (§8.2). The build itself is a
    /// sandboxed task and its output is a digest we can later trust.
    pub async fn build_image(&self, tag: &str, dockerfile: &str) -> Result<(String, String)> {
        let context = tar_with_dockerfile(dockerfile)?;
        let mut stream = self.docker.build_image(
            BuildImageOptions {
                dockerfile: "Dockerfile".to_string(),
                t: Some(tag.to_string()),
                rm: true,
                forcerm: true,
                // The classic builder, deliberately. Asking for BuildKit over
                // this endpoint makes the daemon emit its progress trace as a
                // base64 blob in `aux`, where bollard expects an `ImageId`, and
                // every build dies on `invalid type: string "Cm8KR3No…"`.
                // Driving BuildKit properly needs a grpc session bollard only
                // offers behind its `buildkit` feature; environment images are
                // built once and then cached by digest, so the classic builder
                // is not worth that.
                version: bollard::query_parameters::BuilderVersion::BuilderV1,
                ..Default::default()
            },
            None,
            Some(bollard::body_full(context.into())),
        );
        let mut log = String::new();
        while let Some(item) = stream.next().await {
            match item {
                Ok(info) => {
                    if let Some(s) = info.stream {
                        log.push_str(&s);
                    }
                    if let Some(err) = info.error_detail.and_then(|d| d.message) {
                        log.push_str(&err);
                        return Err(anyhow!("image build failed: {err}\n{log}"));
                    }
                }
                Err(e) => return Err(anyhow!("image build failed: {e}\n{log}")),
            }
        }
        let digest = self.digest_of(tag).await?;
        Ok((digest, log))
    }

    /// The immutable identity of an image — what the fingerprint and the
    /// approval list are keyed on (§5.1/§8.3).
    pub async fn digest_of(&self, image: &str) -> Result<String> {
        let info = self
            .docker
            .inspect_image(image)
            .await
            .with_context(|| format!("inspect {image}"))?;
        if let Some(rd) = info.repo_digests.as_ref().and_then(|d| d.first()) {
            if let Some((_, digest)) = rd.split_once('@') {
                return Ok(digest.to_string());
            }
        }
        // A locally built image has no repo digest until it is pushed; its
        // content id is the next best immutable handle.
        info.id
            .ok_or_else(|| anyhow!("image {image} has neither a repo digest nor an id"))
    }

    /// Crash recovery (§8.1): remove containers we created that no longer
    /// belong to a live task.
    pub async fn reconcile(&self, live_tasks: &[String]) -> Result<usize> {
        let filters = HashMap::from([(
            "label".to_string(),
            vec![format!("{LABEL_OWNER}={OWNER_VALUE}")],
        )]);
        let containers = self
            .docker
            .list_containers(Some(ListContainersOptions {
                all: true,
                filters: Some(filters),
                ..Default::default()
            }))
            .await?;
        let mut removed = 0;
        for c in containers {
            let task = c
                .labels
                .as_ref()
                .and_then(|l| l.get(LABEL_TASK))
                .cloned()
                .unwrap_or_default();
            if !task.is_empty() && live_tasks.contains(&task) {
                continue;
            }
            let Some(id) = c.id else { continue };
            match self
                .docker
                .remove_container(
                    &id,
                    Some(RemoveContainerOptions {
                        force: true,
                        v: false,
                        ..Default::default()
                    }),
                )
                .await
            {
                Ok(()) => {
                    removed += 1;
                    tracing::info!(container = %id, %task, "removed orphaned container");
                }
                Err(e) => tracing::warn!(container = %id, error = %e, "reconcile removal failed"),
            }
        }
        Ok(removed)
    }

    /// Volumes we own, with their labels — the input to cache GC (§9).
    pub async fn our_volumes(&self) -> Result<Vec<(String, HashMap<String, String>)>> {
        let filters = HashMap::from([(
            "label".to_string(),
            vec![format!("{LABEL_OWNER}={OWNER_VALUE}")],
        )]);
        let list = self
            .docker
            .list_volumes(Some(ListVolumesOptions {
                filters: Some(filters),
            }))
            .await?;
        let mut out: Vec<_> = list
            .volumes
            .unwrap_or_default()
            .into_iter()
            .map(|v| (v.name, v.labels))
            .collect();

        // Target caches created before they carried the owner label. Labels
        // are immutable, so match them by worktree label plus our exact name.
        let filters = HashMap::from([("label".to_string(), vec![LABEL_WORKTREE.to_string()])]);
        let legacy = self
            .docker
            .list_volumes(Some(ListVolumesOptions {
                filters: Some(filters),
            }))
            .await?;
        for v in legacy.volumes.unwrap_or_default() {
            if is_legacy_target_volume(&v.name, &v.labels) {
                out.push((v.name, v.labels));
            }
        }
        Ok(out)
    }

    pub async fn remove_volume(&self, name: &str) -> Result<()> {
        self.docker
            .remove_volume(name, Some(RemoveVolumeOptions { force: true }))
            .await
            .with_context(|| format!("remove volume {name}"))?;
        Ok(())
    }

    pub async fn kill(&self, container_name: &str) -> Result<()> {
        self.docker
            .kill_container(container_name, None::<KillContainerOptions>)
            .await
            .ok();
        Ok(())
    }
}

/// Minimal uncompressed tar holding a single `Dockerfile` entry. Agent-supplied
/// Dockerfiles are self-contained by contract (§8.2), so there is no other
/// build context to carry.
fn tar_with_dockerfile(dockerfile: &str) -> Result<Vec<u8>> {
    let content = dockerfile.as_bytes();
    let mut header = [0u8; 512];

    let name = b"Dockerfile";
    header[..name.len()].copy_from_slice(name);
    write_octal(&mut header[100..108], 0o644, 7); // mode
    write_octal(&mut header[108..116], 0, 7); // uid
    write_octal(&mut header[116..124], 0, 7); // gid
    write_octal(&mut header[124..136], content.len() as u64, 11); // size
    write_octal(&mut header[136..148], 0, 11); // mtime
    header[156] = b'0'; // regular file
    header[257..263].copy_from_slice(b"ustar\0");
    header[263..265].copy_from_slice(b"00");
    // Checksum is computed with the checksum field itself read as spaces.
    for b in header[148..156].iter_mut() {
        *b = b' ';
    }
    let sum: u32 = header.iter().map(|b| *b as u32).sum();
    write_octal(&mut header[148..154], sum as u64, 6);
    header[154] = 0;
    header[155] = b' ';

    let mut out = Vec::with_capacity(512 * 4 + content.len());
    out.extend_from_slice(&header);
    out.extend_from_slice(content);
    // Pad the body to a 512-byte boundary, then two zero blocks to end.
    let pad = (512 - content.len() % 512) % 512;
    out.extend(std::iter::repeat_n(0u8, pad));
    out.extend(std::iter::repeat_n(0u8, 1024));
    Ok(out)
}

fn write_octal(field: &mut [u8], value: u64, digits: usize) {
    let text = format!("{value:0digits$o}", digits = digits);
    let bytes = text.as_bytes();
    let n = bytes.len().min(field.len());
    field[..n].copy_from_slice(&bytes[..n]);
    if n < field.len() {
        field[n] = 0;
    }
}

/// Container name for a task, stable and collision-free.
/// `repo` of a `repo:tag` reference; a `:` inside a registry host (`host:5000/x`)
/// is not a tag separator.
pub fn repo_of(reference: &str) -> &str {
    match reference.rfind(':') {
        Some(i) if !reference[i..].contains('/') => &reference[..i],
        _ => reference,
    }
}

pub fn container_name(task_id: &str) -> String {
    format!("rc-task-{}", task_id.replace(|c: char| !c.is_alphanumeric(), "-"))
}

pub fn target_volume(worktree_id: &str) -> String {
    format!("rc-target-{worktree_id}")
}

/// A target cache from before the owner label, recognised by its worktree
/// label and the exact name we would have given it.
fn is_legacy_target_volume(name: &str, labels: &HashMap<String, String>) -> bool {
    !labels.contains_key(LABEL_OWNER)
        && labels
            .get(LABEL_WORKTREE)
            .is_some_and(|w| name == target_volume(w))
}

/// One rustup store for the whole worker: `rust-toolchain.toml` pins differ per
/// project but the toolchains themselves are shared, immutable and large.
pub fn rustup_volume() -> String {
    "rc-rustup".to_string()
}

pub fn registry_volume(project_id: &str) -> String {
    format!("rc-cargo-{project_id}")
}

pub fn workspace_dir(work_root: &Path, worktree_id: &str) -> PathBuf {
    work_root.join(worktree_id)
}

/// Split `repo:tag` or `host/repo:tag`. Digests (`@sha256:`) keep the whole
/// string as repo with no tag.
fn split_repo_tag(image: &str) -> (&str, Option<&str>) {
    if let Some((left, right)) = image.rsplit_once(':') {
        // Avoid treating `sha256:abc` hostless digests as repo:tag when used alone.
        if right.contains('/') {
            return (image, None);
        }
        // `host:5000/repo` has a colon in the host — only split when the right
        // side looks like a tag (no further path separators and not a digest).
        if !right.is_empty() && !right.contains('/') && left.contains('/') {
            return (left, Some(right));
        }
        // `repo:tag` without a registry host.
        if !right.is_empty() && !right.contains('/') && !left.contains('@') {
            return (left, Some(right));
        }
    }
    (image, None)
}

/// Docker credentials for the registry hosting `image`, if the worker has
/// logged in. Looks at `$DOCKER_CONFIG/config.json` then standard paths.
fn registry_credentials_for(image: &str) -> Option<DockerCredentials> {
    let host = image
        .split_once('/')
        .map(|(h, _)| h)
        .filter(|h| h.contains('.') || h.contains(':'))
        .unwrap_or("");
    if host.is_empty() {
        return None;
    }
    let paths = docker_config_paths();
    for path in paths {
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(json) = serde_json::from_str::<serde_json::Value>(&raw) else {
            continue;
        };
        let Some(auths) = json.get("auths").and_then(|a| a.as_object()) else {
            continue;
        };
        // Keys may be `hub.covm.net` or `https://hub.covm.net/v2/`.
        let entry = auths.iter().find(|(k, _)| {
            k.trim_start_matches("https://")
                .trim_start_matches("http://")
                .trim_end_matches('/')
                .starts_with(host)
                || k.contains(host)
        });
        let Some((_, v)) = entry else {
            continue;
        };
        if let Some(auth_b64) = v.get("auth").and_then(|a| a.as_str()) {
            if let Ok(decoded) = base64_decode(auth_b64) {
                if let Some((user, pass)) = decoded.split_once(':') {
                    return Some(DockerCredentials {
                        username: Some(user.to_string()),
                        password: Some(pass.to_string()),
                        serveraddress: Some(host.to_string()),
                        ..Default::default()
                    });
                }
            }
        }
        let username = v.get("username").and_then(|u| u.as_str()).map(str::to_string);
        let password = v.get("password").and_then(|p| p.as_str()).map(str::to_string);
        if username.is_some() || password.is_some() {
            return Some(DockerCredentials {
                username,
                password,
                serveraddress: Some(host.to_string()),
                ..Default::default()
            });
        }
    }
    None
}

fn docker_config_paths() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(dir) = std::env::var("DOCKER_CONFIG") {
        out.push(PathBuf::from(dir).join("config.json"));
    }
    if let Ok(home) = std::env::var("HOME") {
        out.push(PathBuf::from(home).join(".docker/config.json"));
    }
    // Worker data dir is often the process home (`/var/lib/rc-worker`).
    out.push(PathBuf::from("/var/lib/rc-worker/.docker/config.json"));
    // Last resort when the install left credentials under root.
    out.push(PathBuf::from("/root/.docker/config.json"));
    out
}

fn base64_decode(input: &str) -> Result<String> {
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(input.trim())
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(input.trim()))
        .context("decode docker config auth")?;
    String::from_utf8(bytes).context("docker config auth is not utf-8")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_repo_tag_handles_registry_paths() {
        assert_eq!(
            split_repo_tag("hub.covm.net/rc-env:0f5446c3"),
            ("hub.covm.net/rc-env", Some("0f5446c3"))
        );
        assert_eq!(split_repo_tag("alpine:3.19"), ("alpine", Some("3.19")));
    }

    #[test]
    fn the_build_context_is_a_valid_single_entry_tar() {
        let tar = tar_with_dockerfile("FROM rust:1\nRUN echo hi\n").unwrap();
        assert_eq!(&tar[..10], b"Dockerfile");
        assert_eq!(&tar[257..262], b"ustar");
        assert_eq!(tar[156], b'0', "must be typed as a regular file");
        // header + padded body + two terminating blocks
        assert_eq!(tar.len() % 512, 0);
        assert!(tar[tar.len() - 1024..].iter().all(|b| *b == 0));
    }

    #[test]
    fn the_tar_checksum_matches_what_a_reader_will_compute() {
        let tar = tar_with_dockerfile("FROM scratch\n").unwrap();
        let mut header = [0u8; 512];
        header.copy_from_slice(&tar[..512]);
        let stored = std::str::from_utf8(&header[148..154])
            .ok()
            .and_then(|s| u32::from_str_radix(s.trim(), 8).ok())
            .expect("checksum field is octal");
        for b in header[148..156].iter_mut() {
            *b = b' ';
        }
        let computed: u32 = header.iter().map(|b| *b as u32).sum();
        assert_eq!(stored, computed);
    }

    #[test]
    fn the_declared_size_matches_the_payload() {
        let body = "FROM rust:1\n";
        let tar = tar_with_dockerfile(body).unwrap();
        let size = std::str::from_utf8(&tar[124..135])
            .ok()
            .and_then(|s| u64::from_str_radix(s.trim_end_matches('\0').trim(), 8).ok())
            .unwrap();
        assert_eq!(size as usize, body.len());
        assert_eq!(&tar[512..512 + body.len()], body.as_bytes());
    }

    #[test]
    fn object_names_are_derived_predictably() {
        assert_eq!(container_name("t-01J8XYZ"), "rc-task-t-01J8XYZ");
        assert_eq!(target_volume("w-abc"), "rc-target-w-abc");
        assert_eq!(registry_volume("p-abc"), "rc-cargo-p-abc");
    }

    #[test]
    fn legacy_target_volumes_are_ours_only_by_exact_name() {
        let wt = |w: &str| HashMap::from([(LABEL_WORKTREE.to_string(), w.to_string())]);
        assert!(is_legacy_target_volume("rc-target-w-abc", &wt("w-abc")));
        assert!(!is_legacy_target_volume("someone-elses", &wt("w-abc")));
        assert!(!is_legacy_target_volume("rc-target-w-abc", &wt("w-other")));
        let mut owned = wt("w-abc");
        owned.insert(LABEL_OWNER.to_string(), OWNER_VALUE.to_string());
        // Already listed by the owner-label query; must not appear twice.
        assert!(!is_legacy_target_volume("rc-target-w-abc", &owned));
    }

    #[test]
    fn a_tag_is_split_off_but_a_registry_port_is_not() {
        assert_eq!(repo_of("rc-registry/env/0f5446c3:latest"), "rc-registry/env/0f5446c3");
        assert_eq!(repo_of("host:5000/env/x:1"), "host:5000/env/x");
        assert_eq!(repo_of("host:5000/env/x"), "host:5000/env/x");
    }

    #[test]
    fn container_names_never_contain_docker_hostile_characters() {
        let name = container_name("t-01/../evil:latest");
        assert!(name.chars().all(|c| c.is_alphanumeric() || c == '-'));
    }

    #[test]
    fn every_object_carries_the_ownership_label() {
        // §8.1: crash recovery finds our leftovers by label and nothing else's.
        assert_eq!(Sandbox::base_labels()[LABEL_OWNER], OWNER_VALUE);
    }

    #[test]
    fn combined_output_puts_stderr_first() {
        let out = RunOutput {
            stdout: "{\"reason\":\"x\"}".into(),
            stderr: "error: boom".into(),
            ..Default::default()
        };
        assert!(out.combined().starts_with("error: boom"));
    }
}
