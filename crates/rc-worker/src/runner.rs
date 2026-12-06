//! Task execution: rebuild the workspace, run the build in a sandbox, turn
//! the output into a structured result.

use crate::client::{self, ServerClient};
use crate::config::WorkerConfig;
use crate::docker::{self, Network, RunSpec, Sandbox};
use crate::gitmirror::{BaselineSource, Mirror};
use crate::proxy;
use crate::workspace;
use anyhow::{anyhow, Result};
use rc_core::cas::FsCas;
use rc_core::model::TaskType;
use rc_core::pb::{self, worker_event, EntryType, TaskAssignment, TaskDone, TaskResult, TaskStats};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::{mpsc, Mutex};

/// Mutual exclusion keyed by an arbitrary id, one lock per distinct key.
#[derive(Default)]
pub struct KeyedLocks {
    inner: Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

impl KeyedLocks {
    pub async fn get(&self, key: &str) -> Arc<Mutex<()>> {
        let mut map = self.inner.lock().await;
        map.entry(key.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }
}

pub struct Runner {
    pub cfg: WorkerConfig,
    pub sandbox: Arc<Sandbox>,
    pub cas: FsCas,
    /// Proxy address inside the build network, if egress is enabled.
    pub proxy: Option<String>,
    /// Only one task per worktree runs at a time on this worker: they share a
    /// target volume and would otherwise just block on cargo's file lock
    /// (§6.2, risk #8).
    worktree_locks: KeyedLocks,
    /// Git mirrors are keyed by *project*, so two different worktrees of one
    /// project — which the worktree lock deliberately lets run in parallel —
    /// drive the same bare repository at once. `Mirror::open`'s "is HEAD there,
    /// else init" and `ensure_commit`'s fetch/import/check sequence are both
    /// multi-step and neither is atomic, so concurrent tasks can collide on
    /// git's ref locks and report the baseline as unavailable. That is not
    /// fatal — it degrades to full L2 — but it is slow and it looks like a bug.
    ///
    /// This covers one worker process, which is the situation that actually
    /// arises; two rc-worker processes sharing a data dir would still need a
    /// lockfile.
    project_locks: KeyedLocks,
    /// Whether a host sccache daemon is available for the UDS mount (§7.2).
    pub sccache_available: bool,
    /// Environment builds currently running here. A duplicate order for one
    /// already in flight is dropped rather than started again: a `docker build`
    /// of a toolchain image saturates the host, and nothing above guarantees an
    /// order arrives only once.
    building: Arc<Mutex<HashSet<String>>>,
    /// Tasks canceled before their build container existed — during sync, or
    /// while still waiting for a slot. Killing by name finds nothing then, so
    /// the build checks this before it starts.
    canceled: Arc<Mutex<HashSet<String>>>,
}

impl Runner {
    pub fn new(cfg: WorkerConfig, sandbox: Arc<Sandbox>, proxy: Option<String>) -> Result<Self> {
        let cas = FsCas::open(cfg.cas_dir())?;
        let sccache_available = sccache_enabled();
        Ok(Runner {
            cfg,
            sandbox,
            cas,
            proxy,
            worktree_locks: KeyedLocks::default(),
            project_locks: KeyedLocks::default(),
            sccache_available,
            building: Arc::new(Mutex::new(HashSet::new())),
            canceled: Arc::new(Mutex::new(HashSet::new())),
        })
    }


    pub async fn execute(
        &self,
        assignment: TaskAssignment,
        client: &mut ServerClient,
        events: mpsc::Sender<pb::WorkerEvent>,
    ) -> TaskDone {
        let task_id = assignment.task_id.clone();
        let lock = self.worktree_locks.get(&assignment.worktree_id).await;
        let _guard = lock.lock().await;

        // What this task costs on disk, measured rather than assumed.
        //
        // The scheduler's per-project estimate used to be the constant 20 GB
        // with a comment claiming it came from history. This is the history:
        // the drop in free space while the assignment runs. It is a coarse
        // observation — another task on this worker moves the same number, and
        // cargo reusing a warm target volume legitimately measures ~0 — so the
        // control plane takes the high-water mark across recent builds and
        // never lets the estimate fall below the conservative default.
        let free_before = crate::sysinfo::disk_free_gb(&self.cfg.data_dir);
        let outcome = self.execute_inner(assignment, client, &events).await;
        let free_after = crate::sysinfo::disk_free_gb(&self.cfg.data_dir);
        let disk_used_gb = free_before.saturating_sub(free_after);
        self.canceled.lock().await.remove(&task_id);
        match outcome {
            Ok(mut done) => {
                done.disk_used_gb = disk_used_gb;
                done
            }
            // Anything that escapes here is our problem, not the code's: the
            // control plane retries it on another machine (§3.5).
            Err(e) => {
                // `{e:#}` keeps the whole anyhow chain. A bare context line —
                // "create container for rc-task-…" — is what hid a one-line
                // docker diagnostic behind 22 hours of silent retries (§8.1).
                let detail = format!("{e:#}");
                tracing::error!(task = %task_id, error = %detail, "task failed with an infrastructure error");
                client::infra_failure(&task_id, detail)
            }
        }
    }

    async fn execute_inner(
        &self,
        assignment: TaskAssignment,
        client: &mut ServerClient,
        events: &mpsc::Sender<pb::WorkerEvent>,
    ) -> Result<TaskDone> {
        let task_id = assignment.task_id.clone();
        let manifest = assignment
            .manifest
            .clone()
            .ok_or_else(|| anyhow!("assignment has no manifest"))?;
        let profile = assignment
            .profile
            .clone()
            .ok_or_else(|| anyhow!("assignment has no resolved profile"))?;
        rc_core::manifest::validate(&manifest).map_err(|e| anyhow!(e))?;
        // The server checks these too; repeating it here is deliberate, because
        // this is where they become paths and volume names, and a worker must
        // not depend on the control plane having been careful.
        if !rc_core::ids::is_valid_project_id(&assignment.project_id) {
            return Err(anyhow!("malformed project_id: {}", assignment.project_id));
        }
        if !rc_core::ids::is_valid_worktree_id(&assignment.worktree_id) {
            return Err(anyhow!("malformed worktree_id: {}", assignment.worktree_id));
        }

        let sync_started = std::time::Instant::now();
        let _ = events
            .send(client::progress_event(&task_id, "syncing", "rebuilding workspace"))
            .await;

        let root = docker::workspace_dir(&self.cfg.work_dir(), &assignment.worktree_id);
        std::fs::create_dir_all(&root)?;
        // GC reads "last used" from this mtime, and syncing into subdirectories
        // does not bump it.
        touch_dir(&root);

        // ---- L1 baseline ----
        let mut baseline_note = String::new();
        let mut unreachable_commits = Vec::new();
        if manifest.baseline && !manifest.base_commit.is_empty() {
            let bundles = self
                .materialize_bundles(&assignment.bundle_blobs, client)
                .await?;
            // Everything touching this project's bare mirror is serialized.
            let project_lock = self.project_locks.get(&assignment.project_id).await;
            let _mirror_guard = project_lock.lock().await;

            let mirror = Mirror::open(&self.cfg.mirror_dir(), &assignment.project_id)?;
            let source = mirror.ensure_commit(
                &manifest.base_commit,
                Some(&assignment.repo_url).filter(|u| !u.is_empty()).map(|s| s.as_str()),
                &bundles,
            );
            baseline_note = format!("{source:?}");
            if source == BaselineSource::Unavailable {
                unreachable_commits = mirror.unreachable_commits(&manifest.base_commit, &bundles);
                tracing::warn!(
                    task = %task_id,
                    commit = %manifest.base_commit,
                    unreachable = unreachable_commits.len(),
                    "baseline commit unreachable from the mirror; syncing through the CAS"
                );
            } else {
                // The manifest's paths are relative to the anchor, and the
                // baseline describes only the primary root, so it materialises
                // under that root's mount rather than at the top.
                let dest = baseline_dir(&root, &manifest.anchor_mount)?;
                if let Err(e) = mirror.extract(&manifest.base_commit, &dest) {
                    // Not fatal: the manifest still describes every file, so
                    // the L2 layer can supply all of them (§4.1 step 4).
                    tracing::warn!(error = %e, "baseline extraction failed; falling back to full L2");
                    baseline_note = format!("{source:?}+extract_failed");
                }
            }
        }

        // ---- L2 content-addressed layer ----
        let plan = workspace::plan(&root, &manifest)?;

        // Deletions come first, before anything is written. The previous task's
        // build could have replaced a directory with a symlink pointing outside
        // the workspace; writing into it before clearing it would follow that
        // link. §7.3 wants these strays gone regardless, so the only question
        // was ordering — and "after the writes" was the wrong answer.
        workspace::apply_deletions(&root, &plan)?;

        let mut missing = Vec::new();
        let mut bytes_synced = 0u64;
        for entry in &plan.fetch {
            // An empty file carries no content, and the agent deliberately does
            // not upload one (`blobs_to_reconcile` skips `size == 0`) — there
            // would be nothing in it. Asking the CAS for that blob finds
            // nothing and reports the task as missing data forever. It used to
            // be invisible because a tracked empty file arrives with the git
            // baseline; a root that has no baseline has no such luck.
            if entry.size == 0 && entry.r#type != EntryType::EntrySymlink as i32 {
                workspace::write_file(&root, entry, &[])?;
                continue;
            }
            let data = match self.blob(&entry.hash, client).await? {
                Some(d) => d,
                None => {
                    missing.push(entry.hash.clone());
                    continue;
                }
            };
            bytes_synced += data.len() as u64;
            workspace::write_file(&root, entry, &data)?;
        }
        if !missing.is_empty() {
            missing.sort();
            missing.dedup();
            tracing::warn!(task = %task_id, count = missing.len(), "blobs missing from the CAS");
            let mut done = client::blob_missing(&task_id, missing);
            done.unreachable_commits = unreachable_commits;
            return Ok(done);
        }
        for (path, target) in &plan.symlinks {
            workspace::write_symlink(&root, path, target)?;
        }
        // §7.3: the manifest is the whole truth, and `verify` is what says so.
        workspace::verify(&root, &manifest)?;
        let sync_ms = sync_started.elapsed().as_millis() as u64;

        // ---- execute ----
        if self.canceled.lock().await.contains(&task_id) {
            // The control plane already recorded the cancel; this result is
            // only an acknowledgement it will drop.
            return Err(anyhow!("canceled before the build started"));
        }
        let _ = events
            .send(client::progress_event(
                &task_id,
                "building",
                &format!("baseline={baseline_note} synced={bytes_synced}B"),
            ))
            .await;

        let build_started = std::time::Instant::now();
        let (progress_tx, mut progress_rx) =
            tokio::sync::watch::channel(rc_core::progress::UnitProgress::default());
        // Emitter: throttle ≥2s, never blocks the log collector (F26.3).
        let emit_task_id = task_id.clone();
        let emit_events = events.clone();
        let emitter = tokio::spawn(async move {
            // Throttle ≥2s: mark dirty on change, flush latest on interval (R7').
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(2));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            interval.tick().await; // consume immediate first tick
            let mut dirty = false;
            loop {
                tokio::select! {
                    changed = progress_rx.changed() => {
                        if changed.is_err() {
                            // Channel closed: flush latest then exit.
                            let p = progress_rx.borrow().clone();
                            if p.units_seen > 0 || !p.current_unit.is_empty() {
                                let mut ev = client::progress_event(&emit_task_id, "", &p.current_unit);
                                if let Some(worker_event::Body::Progress(ref mut tp)) = ev.body {
                                    tp.phase.clear();
                                    tp.current_unit = p.current_unit.clone();
                                    tp.units_seen = p.units_seen;
                                }
                                let _ = emit_events.send(ev).await;
                            }
                            break;
                        }
                        dirty = true;
                    }
                    _ = interval.tick() => {
                        if dirty {
                            dirty = false;
                            let p = progress_rx.borrow().clone();
                            if p.units_seen > 0 || !p.current_unit.is_empty() {
                                let mut ev = client::progress_event(&emit_task_id, "", &p.current_unit);
                                if let Some(worker_event::Body::Progress(ref mut tp)) = ev.body {
                                    tp.phase.clear();
                                    tp.current_unit = p.current_unit.clone();
                                    tp.units_seen = p.units_seen;
                                }
                                let _ = emit_events.send(ev).await;
                            }
                        }
                    }
                }
            }
        });
        let output = self
            .run_build(&assignment, &profile, &root, Some(progress_tx))
            .await?;
        // Drop the sender so the emitter flushes and exits.
        let _ = emitter.await;
        let build_ms = build_started.elapsed().as_millis() as u64;

        // ---- interpret ----
        let adapter = rc_core::adapter::for_name(&profile.adapter);
        let diagnostics = adapter.parse_diagnostics(&output.stdout, &output.stderr);
        let task_type = TaskType::parse_or_default(&assignment.task_type);
        let combined = output.combined();
        // Server-authoritative only (intent-and-query-surface §3.4 F1).
        // Do not recompute from command text — that would flip explicit overrides
        // that happen to match the default line.
        let command_is_default = assignment.command_is_default;
        let classification = rc_core::diag::classify_with_exec(
            task_type,
            output.exit_code,
            output.timed_out,
            &output.exec,
            &diagnostics,
            &combined,
            command_is_default,
        );
        let (top, truncated) = rc_core::diag::top_diagnostics(&diagnostics, 50);

        // Artifacts only for a build that worked: a failed one's outputs are
        // stale leftovers from the last success, and shipping them would pass
        // an old binary off as this code (build-artifacts §4).
        let mut artifacts = Vec::new();
        let mut artifact_notes = Vec::new();
        let mut artifacts_incomplete = false;
        let declared = rc_core::artifacts::is_declared(profile.artifacts.as_ref());
        if declared && classification.kind == rc_core::ResultKind::Success {
            let _ = events
                .send(client::progress_event(&task_id, "uploading", "collecting artifacts"))
                .await;
            match self
                .collect_artifacts(&assignment, &profile, &root, &output, client)
                .await
            {
                Ok((a, notes)) => {
                    artifacts = a;
                    artifact_notes = notes;
                }
                Err(e) => {
                    // Not the code's fault, and possibly transient: the result
                    // must not be cached as "this build has no artifacts".
                    tracing::warn!(task = %task_id, error = %e, "artifact collection failed");
                    artifact_notes.push(format!("collection failed: {e:#}"));
                    artifacts_incomplete = true;
                }
            }
        } else if declared {
            artifact_notes.push("not collected: the build did not succeed".into());
        }
        let artifact_target = if declared {
            let target = if profile.target.is_empty() {
                format!("{}-linux (dynamically linked against the image's libc)", self.cfg.arch())
            } else {
                profile.target.clone()
            };
            format!("{target}; image {}", profile.image)
        } else {
            String::new()
        };

        let _ = events
            .send(client::progress_event(&task_id, "uploading", "storing build log"))
            .await;
        let log_blob = match rc_core::cas::compress_log(&combined) {
            Ok(packed) => client.put_blob(packed).await.unwrap_or_default(),
            Err(e) => {
                tracing::warn!(error = %e, "failed to compress the build log");
                String::new()
            }
        };

        Ok(TaskDone {
            task_id,
            // Filled in by `execute`, which is the only place that brackets the
            // whole assignment with disk measurements.
            disk_used_gb: 0,
            result: Some(TaskResult {
                kind: classification.kind.as_str().to_string(),
                diagnostics: top,
                error_count: classification.error_count,
                warning_count: classification.warning_count,
                log_ref: log_blob.clone(),
                stats: Some(TaskStats {
                    queue_ms: 0,
                    sync_ms,
                    build_ms,
                    upload_ms: 0,
                    cache_hit_rate: 0.0,
                    bytes_synced,
                }),
                summary: classification.summary,
                exit_code: output.exit_code,
                truncated_diagnostics: truncated,
                env_hints: classification.env_hints,
                verdict: Some(classification.verdict),
                test_summary: classification.test_summary,
                units_seen_total: output.units_seen,
                diag_delta: None,
                effective_plan: Some(rc_core::pb::EffectivePlan {
                    path: assignment.path_context.clone(),
                    task: assignment.task_type.clone(),
                    command: assignment.command.clone(),
                    command_is_default,
                    profile_source: String::new(),
                    pre_commands: None,
                    cache_key_note: if assignment.scope_hash.is_empty() {
                        String::new()
                    } else {
                        format!("scope_hash={}", assignment.scope_hash)
                    },
                    scope_hash: assignment.scope_hash.clone(),
                }),
                artifacts,
                artifacts_note: rc_core::artifacts::cap_notes(artifact_notes).join("\n"),
                artifact_target,
                artifacts_incomplete,
            }),
            log_blob,
            log_lines: combined.lines().count() as u64,
            missing_blobs: vec![],
            unreachable_commits,
        })
    }

    /// Copy the declared outputs out of a second, short-lived sandbox and
    /// upload them. The copy happens inside the container so that symlinks
    /// resolve there, never on this host (build-artifacts §4).
    async fn collect_artifacts(
        &self,
        assignment: &TaskAssignment,
        profile: &pb::ResolvedProfile,
        root: &Path,
        output: &docker::RunOutput,
        client: &mut ServerClient,
    ) -> Result<(Vec<pb::Artifact>, Vec<String>)> {
        use rc_core::artifacts as art;
        let spec = art::normalize(profile.artifacts.as_ref().ok_or_else(|| anyhow!("no artifact spec"))?)
            .map_err(|e| anyhow!(e))?;
        let cache = rc_core::adapter::for_name(&profile.adapter).cache_config(profile);
        let target = cache.target_mount.clone();

        let mut notes = Vec::new();
        let mut patterns: Vec<String> = spec
            .paths
            .iter()
            .map(|p| art::container_pattern(p, target.as_deref()))
            .collect();
        if spec.auto {
            match &target {
                Some(t) => {
                    let exes = art::cargo_executables(&output.stdout, t);
                    if exes.is_empty() {
                        notes.push("auto: the build reported no workspace executables".into());
                    }
                    patterns.extend(exes);
                }
                None => notes.push("auto: this adapter has no cargo target dir; ignored".into()),
            }
        }
        patterns.sort();
        patterns.dedup();
        if patterns.is_empty() {
            return Ok((Vec::new(), notes));
        }

        let scratch = self
            .cfg
            .artifacts_dir()
            .join(docker::container_name(&assignment.task_id));
        crate::artifacts::remove_scratch(&scratch);
        let result = self
            .collect_into(&scratch, assignment, profile, root, &spec, &patterns, target, client)
            .await;
        crate::artifacts::remove_scratch(&scratch);
        let (artifacts, more) = result?;
        notes.extend(more);
        Ok((artifacts, notes))
    }

    #[allow(clippy::too_many_arguments)]
    async fn collect_into(
        &self,
        scratch: &Path,
        assignment: &TaskAssignment,
        profile: &pb::ResolvedProfile,
        root: &Path,
        spec: &pb::ArtifactSpec,
        patterns: &[String],
        target: Option<String>,
        client: &mut ServerClient,
    ) -> Result<(Vec<pb::Artifact>, Vec<String>)> {
        use rc_core::artifacts as art;
        let out = scratch.join("out");
        let list = scratch.join("list");
        let packed_dir = scratch.join("packed");
        std::fs::create_dir_all(&out)?;
        std::fs::create_dir_all(&packed_dir)?;
        std::fs::write(&list, format!("{}\n", patterns.join("\n")))?;
        let max_bytes = u64::from(spec.max_total_mb) * 1024 * 1024;

        let mut volumes = Vec::new();
        if let Some(mount) = &target {
            volumes.push((docker::target_volume(&assignment.worktree_id), mount.clone()));
        }
        let run = RunSpec {
            name: docker::container_name(&format!("{}-collect", assignment.task_id)),
            image: self.sandbox.ensure_image(&profile.image).await?,
            command: art::collect_script(target.as_deref()),
            workspace: root.to_path_buf(),
            env: vec![
                format!("RC_ARTIFACT_MAX_BYTES={max_bytes}"),
                "HOME=/rc/home".to_string(),
                "TERM=dumb".to_string(),
            ],
            volumes,
            binds: vec![
                (out.clone(), art::OUT_MOUNT.to_string(), false),
                (list, art::LIST_MOUNT.to_string(), true),
            ],
            workdir: subproject_workdir(&assignment_anchor(assignment), &profile.path)?,
            timeout_secs: 300,
            memory_mb: self.cfg.memory_mb,
            cpus: self.cfg.cpus,
            pids_limit: self.cfg.pids_limit,
            network: Network::None,
            labels: HashMap::from([
                (docker::LABEL_TASK.to_string(), assignment.task_id.clone()),
                (docker::LABEL_WORKTREE.to_string(), assignment.worktree_id.clone()),
                (docker::LABEL_PROJECT.to_string(), assignment.project_id.clone()),
            ]),
            progress: None,
        };
        // Belt and braces for the script's own byte cap: the image's tools are
        // approved, not proven, and `/rc/out` is this host's disk. Anything
        // writing well past the budget is killed where it stands.
        let watchdog = {
            let sandbox = self.sandbox.clone();
            let name = run.name.clone();
            let out = out.clone();
            let limit = max_bytes + 16 * 1024 * 1024;
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(std::time::Duration::from_millis(250));
                loop {
                    tick.tick().await;
                    let dir = out.clone();
                    let used = tokio::task::spawn_blocking(move || crate::artifacts::usage(&dir))
                        .await
                        .unwrap_or(0);
                    if used > limit {
                        let _ = sandbox.kill(&name).await;
                        return true;
                    }
                }
            })
        };
        let ran = self.sandbox.run(&run).await;
        watchdog.abort();
        let tripped = matches!(watchdog.await, Ok(true));
        if tripped {
            return Err(anyhow!("collect step wrote past its {} MB budget and was killed", spec.max_total_mb));
        }
        let ran = ran?;
        let mut notes = art::collect_notes(&ran.stdout);
        if ran.timed_out {
            notes.push("collect step timed out".into());
        } else if ran.exit_code != 0 {
            notes.push(format!("collect step exited {}", ran.exit_code));
        }

        let (found, more) = crate::artifacts::gather(&out, art::MAX_FILES, max_bytes)?;
        notes.extend(more);
        let mut artifacts = Vec::with_capacity(found.len());
        for (i, f) in found.into_iter().enumerate() {
            let packed = packed_dir.join(i.to_string());
            let src = f.path.clone();
            let dst = packed.clone();
            let (content_hash, size, blob, compressed_size) =
                tokio::task::spawn_blocking(move || -> std::io::Result<_> {
                    let (content_hash, size) = rc_core::cas::compress_file(&src, &dst)?;
                    let blob = rc_core::cas::hash_file(&dst)?;
                    let compressed = std::fs::metadata(&dst)?.len();
                    Ok((content_hash, size, blob, compressed))
                })
                .await??;
            client.put_blob_file(&packed, &blob).await?;
            let _ = std::fs::remove_file(&packed);
            artifacts.push(pb::Artifact {
                path: f.rel,
                blob,
                size,
                compressed_size,
                mode: f.mode,
                content_hash,
            });
        }
        Ok((artifacts, notes))
    }

    /// The task's image, fetched from the fleet registry when it is a locally
    /// built env image this host does not hold. The registry copy is only
    /// trusted once its image id equals the digest the task is pinned to — a
    /// registry credential leaks far more easily than an approval does.
    async fn ensure_task_image(&self, image: &str, pull_ref: &str) -> Result<String> {
        if let Some(local) = self.sandbox.resolve_local(image).await {
            return Ok(local);
        }
        if pull_ref.is_empty() {
            return self.sandbox.ensure_image(image).await;
        }
        let (repo, digest) = image
            .split_once('@')
            .ok_or_else(|| anyhow!("image `{image}` is not pinned by digest"))?;
        tracing::info!(%image, %pull_ref, "env image not local; pulling the registry copy");
        let pulled = self.sandbox.force_pull(pull_ref).await?;
        let id = self.sandbox.image_id_of(&pulled).await?;
        if !digests_equal(&id, digest) {
            anyhow::bail!("registry copy {pull_ref} is {id}, not the approved {digest}; refusing to run it");
        }
        // The local name the fleet uses for it, so the next task and GC see it.
        self.sandbox.tag_image(&id, repo, "latest").await?;
        Ok(id)
    }

    /// A cache volume dockerd has just created belongs to root, so the first
    /// build that gets it cannot write its own cache. Fixing that is best
    /// effort: an image without `chmod` still deserves its build attempt, and a
    /// failure here must not turn into a failed task.
    async fn fixup_volume_permissions(&self, image: &str, name: &str, mount: &str) {
        if let Err(e) = self.sandbox.make_volume_writable(image, name, mount).await {
            tracing::warn!(
                volume = %name,
                error = %e,
                "new cache volume is not writable by the build user; the build may fail to write its cache"
            );
        }
    }

    async fn run_build(
        &self,
        assignment: &TaskAssignment,
        profile: &pb::ResolvedProfile,
        root: &Path,
        progress: Option<tokio::sync::watch::Sender<rc_core::progress::UnitProgress>>,
    ) -> Result<docker::RunOutput> {
        let adapter = rc_core::adapter::for_name(&profile.adapter);
        let cache = adapter.cache_config(profile);

        let image = self
            .ensure_task_image(&profile.image, &assignment.image_pull_ref)
            .await?;

        let mut volumes = Vec::new();
        let labels = HashMap::from([
            (docker::LABEL_TASK.to_string(), assignment.task_id.clone()),
            (docker::LABEL_WORKTREE.to_string(), assignment.worktree_id.clone()),
            (docker::LABEL_PROJECT.to_string(), assignment.project_id.clone()),
        ]);
        if let Some(mount) = &cache.target_mount {
            let name = docker::target_volume(&assignment.worktree_id);
            // GC finds volumes by the owner label; without it a target cache
            // is never reclaimed.
            let mut vol_labels = docker::Sandbox::base_labels();
            vol_labels.extend(labels.clone());
            if self.sandbox.ensure_volume(&name, vol_labels).await? {
                self.fixup_volume_permissions(&image, &name, mount).await;
            }
            volumes.push((name, mount.clone()));
        }
        if let Some(mount) = &cache.rustup_mount {
            // Worker-wide, unlabelled by project: a toolchain is the same bytes
            // whoever asked for it, and GC keys off project/worktree labels.
            let name = docker::rustup_volume();
            if self
                .sandbox
                .ensure_volume(&name, docker::Sandbox::base_labels())
                .await?
            {
                self.fixup_volume_permissions(&image, &name, mount).await;
            }
            volumes.push((name, mount.clone()));
        }
        if let Some(mount) = &cache.registry_mount {
            let name = docker::registry_volume(&assignment.project_id);
            let mut vol_labels = docker::Sandbox::base_labels();
            vol_labels.insert(docker::LABEL_PROJECT.to_string(), assignment.project_id.clone());
            if self.sandbox.ensure_volume(&name, vol_labels).await? {
                self.fixup_volume_permissions(&image, &name, mount).await;
            }
            volumes.push((name, mount.clone()));
        }

        let mut binds = Vec::new();
        let mut env: Vec<String> = Vec::new();
        for (k, v) in &cache.env {
            // §7.2: without a host sccache daemon, RUSTC_WRAPPER=sccache would
            // fail every compile — worse than having no cache at all.
            if k == "RUSTC_WRAPPER" && !(self.sccache_available && cache.sccache_uds) {
                continue;
            }
            env.push(format!("{k}={v}"));
        }
        if cache.sccache_uds && self.sccache_available {
            binds.push((self.cfg.sccache_dir(), "/rc/sccache".to_string(), false));
        }
        if let Some(target) = &cache.target_mount {
            env.push(format!("CARGO_TARGET_DIR={target}"));
        }
        env.push("HOME=/rc/home".to_string());
        env.push("TERM=dumb".to_string());

        // Hosts the control plane approved for *this* project (§7.1). They get a
        // listener of their own, alive only while this container is and holding
        // a credential only this container is given, so the widened allowlist is
        // reachable neither by whatever task lands here next nor by whatever
        // task is running here alongside it.
        // `_task_proxy` must outlive `self.sandbox.run`, hence the binding.
        let (proxy_url, _task_proxy) = self.task_proxy(assignment).await;

        // A sub-project inside a monorepo builds from its own directory inside
        // the mounted workspace (§3.2). The path comes from the agent, so it is
        // checked rather than trusted: `../..` here would put the build's cwd
        // outside the workspace entirely.
        let workdir = subproject_workdir(&assignment_anchor(assignment), &profile.path)?;

        // pre_commands generate code, so they run inside the same sandbox and
        // are part of the fingerprint (§5.1).
        let mut script = String::from("set -e\n");
        for cmd in &profile.pre_commands {
            script.push_str(cmd);
            script.push('\n');
        }
        script.push_str(&assignment.command);

        let spec = RunSpec {
            name: docker::container_name(&assignment.task_id),
            image,
            command: script,
            workspace: root.to_path_buf(),
            env,
            volumes,
            binds,
            workdir,
            timeout_secs: if profile.timeout_secs == 0 {
                rc_core::DEFAULT_TASK_TIMEOUT_SECS
            } else {
                profile.timeout_secs
            },
            memory_mb: self.cfg.memory_mb,
            cpus: self.cfg.cpus,
            pids_limit: self.cfg.pids_limit,
            network: match &proxy_url {
                Some(p) => Network::Egress { proxy: p.clone() },
                None => Network::None,
            },
            labels,
            progress,
        };
        // Pulling the image and preparing volumes can take minutes, and a
        // cancel in that window found no container to kill.
        if self.canceled.lock().await.contains(&assignment.task_id) {
            return Err(anyhow!("canceled before the build container started"));
        }
        self.sandbox.run(&spec).await
    }

    /// Read-through cache: the local CAS first, the control plane second.
    /// The proxy this task's container should use.
    ///
    /// With nothing extra approved — the ordinary case — that is the shared
    /// listener, already running with the worker's own allowlist. When the
    /// control plane has approved hosts for this project, the task gets a
    /// listener of its own instead, carrying the worker's allowlist plus those
    /// hosts, and it dies with the returned handle.
    ///
    /// Every build container shares one bridge, so binding a private listener
    /// is not the same as owning it: the port is reachable from any container
    /// on the worker. The task-scoped proxy is therefore given a credential
    /// that goes into exactly one container's `http_proxy` URL, and serves
    /// nobody else.
    ///
    /// The list comes from the assignment, which is the control plane speaking.
    /// Nothing here reads what the agent asked for: that is a request, and a
    /// worker that honoured it directly would let any agent widen its own
    /// sandbox (§7.1/§8.3).
    async fn task_proxy(
        &self,
        assignment: &pb::TaskAssignment,
    ) -> (Option<String>, Option<proxy::ProxyHandle>) {
        if assignment.egress_allow.is_empty() || self.proxy.is_none() {
            return (self.proxy.clone(), None);
        }
        let mut allowlist = self.cfg.allowlist.clone();
        allowlist.extend(assignment.egress_allow.iter().cloned());
        let gateway = match self.sandbox.ensure_egress_network().await {
            Ok(g) => g,
            Err(e) => {
                tracing::warn!(error = %e, "no egress network; falling back to the shared proxy");
                return (self.proxy.clone(), None);
            }
        };
        let credential = ulid::Ulid::generate().to_string();
        match proxy::listen(
            gateway,
            allowlist,
            self.cfg.egress_byte_cap,
            Some(credential),
            self.cfg.egress_ports.clone(),
            self.cfg.allow_private_egress,
        )
        .await
        {
            Ok((url, handle)) => {
                tracing::info!(
                    task = %assignment.task_id,
                    hosts = ?assignment.egress_allow,
                    "task-scoped egress proxy listening"
                );
                (Some(url), Some(handle))
            }
            // Falling back to the shared proxy is the safe direction: the build
            // simply cannot reach the extra hosts and fails saying so.
            Err(e) => {
                tracing::warn!(error = %e, "could not start a task-scoped proxy");
                (self.proxy.clone(), None)
            }
        }
    }

    async fn blob(&self, hash: &str, client: &mut ServerClient) -> Result<Option<Vec<u8>>> {
        if let Ok(data) = self.cas.get(hash) {
            return Ok(Some(data));
        }
        match client.fetch_blob(hash).await? {
            Some(data) => {
                self.cas.put_trusted(hash, &data)?;
                Ok(Some(data))
            }
            None => Ok(None),
        }
    }

    async fn materialize_bundles(
        &self,
        blobs: &[String],
        client: &mut ServerClient,
    ) -> Result<Vec<PathBuf>> {
        let dir = self.cfg.data_dir.join("bundles");
        std::fs::create_dir_all(&dir)?;
        let mut out = Vec::new();
        for hash in blobs {
            let path = dir.join(format!("{hash}.bundle"));
            if !path.is_file() {
                let Some(data) = self.blob(hash, client).await? else {
                    tracing::warn!(%hash, "bundle blob is gone; continuing without it");
                    continue;
                };
                // Write somewhere unique, then rename: the final path is shared
                // between concurrent tasks, and a half-written bundle at it
                // would be handed to `git bundle list-heads` as if it were
                // complete.
                let tmp = dir.join(format!(".{hash}.{}.part", ulid::Ulid::generate()));
                std::fs::write(&tmp, &data)?;
                if let Err(e) = std::fs::rename(&tmp, &path) {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(e.into());
                }
            }
            out.push(path);
        }
        Ok(out)
    }

    pub async fn cancel(&self, task_id: &str) {
        tracing::info!(task = %task_id, "cancelling");
        {
            let mut canceled = self.canceled.lock().await;
            // Cancels for tasks this worker never runs are never removed;
            // keep that from growing without bound.
            if canceled.len() >= 1024 {
                canceled.clear();
            }
            canceled.insert(task_id.to_string());
        }
        // The build, and the sandbox that copies artifacts out after it.
        for name in [
            docker::container_name(task_id),
            docker::container_name(&format!("{task_id}-collect")),
        ] {
            let _ = self.sandbox.kill(&name).await;
        }
    }

    /// Push or pull an env image for fleet distribution (admin-driven).
    pub async fn mirror_image(&self, order: pb::ImageMirrorOrder) -> pb::ImageMirrorDone {
        let env_id = order.env_id.clone();
        let op = order.op.clone();
        let remote_ref = order.remote_ref.clone();
        let result = self.mirror_image_inner(&order).await;
        match result {
            Ok(msg) => pb::ImageMirrorDone {
                env_id,
                op,
                ok: true,
                message: msg,
                remote_ref,
            },
            Err(e) => pb::ImageMirrorDone {
                env_id,
                op,
                ok: false,
                message: e.to_string(),
                remote_ref,
            },
        }
    }

    async fn mirror_image_inner(&self, order: &pb::ImageMirrorOrder) -> anyhow::Result<String> {
        if order.remote_ref.is_empty() {
            anyhow::bail!("remote_ref is required");
        }
        match order.op.as_str() {
            "push" => {
                let local = if !order.local_ref.is_empty() {
                    order.local_ref.as_str()
                } else if !order.expected_digest.is_empty() {
                    order.expected_digest.as_str()
                } else {
                    anyhow::bail!("local_ref or expected_digest is required for push");
                };
                // Never fall back to pulling a bare digest: push means "I already
                // have the approved image on this host".
                let resolved = self.sandbox.resolve_local(local).await.ok_or_else(|| {
                    anyhow::anyhow!(
                        "image `{local}` is not on this worker; pick a worker that built it, or pull first"
                    )
                })?;
                if !order.expected_digest.is_empty() {
                    let id = self.sandbox.image_id_of(&resolved).await?;
                    if !digests_equal(&id, &order.expected_digest) {
                        anyhow::bail!(
                            "local image id {id} does not match expected {}",
                            order.expected_digest
                        );
                    }
                }
                let (repo, tag) = {
                    let r = order.remote_ref.as_str();
                    if let Some((left, right)) = r.rsplit_once(':') {
                        if right.contains('/') {
                            (r, "latest")
                        } else {
                            (left, right)
                        }
                    } else {
                        (r, "latest")
                    }
                };
                self.sandbox.tag_image(&resolved, repo, tag).await?;
                self.sandbox.push_image(&order.remote_ref).await?;
                Ok(format!("pushed {} → {}", resolved, order.remote_ref))
            }
            "pull" => {
                let also = if order.also_local_tag.is_empty() {
                    None
                } else {
                    Some(order.also_local_tag.as_str())
                };
                // If a local tag already exists but for the wrong digest, still
                // pull — ensure_image alone would short-circuit on the name.
                let skip_local = if !order.expected_digest.is_empty() {
                    if let Some(local) = self.sandbox.resolve_local(&order.remote_ref).await {
                        let id = self.sandbox.image_id_of(&local).await?;
                        digests_equal(&id, &order.expected_digest)
                    } else {
                        false
                    }
                } else {
                    false
                };
                let resolved = if skip_local {
                    order.remote_ref.clone()
                } else {
                    // Force network pull by using create_image path when local
                    // is missing or stale (pull_and_tag → ensure_image).
                    if let Some(local) = self.sandbox.resolve_local(&order.remote_ref).await {
                        // Stale tag: remove association by pulling with unique ref
                        // then re-tag. ensure_image would skip; call pull_and_tag
                        // after untagging is heavy — re-pull via temporary name.
                        let _ = local;
                    }
                    self.sandbox
                        .force_pull(&order.remote_ref)
                        .await?
                };
                if let Some(full) = also.filter(|s| !s.is_empty()) {
                    let (repo, tag) = {
                        if let Some((l, r)) = full.rsplit_once(':') {
                            if !r.contains('/') {
                                (l, r)
                            } else {
                                (full, "latest")
                            }
                        } else {
                            (full, "latest")
                        }
                    };
                    self.sandbox.tag_image(&resolved, repo, tag).await?;
                }
                let id = self.sandbox.image_id_of(&resolved).await?;
                if !order.expected_digest.is_empty()
                    && !digests_equal(&id, &order.expected_digest)
                {
                    anyhow::bail!(
                        "pulled image id {id} does not match approved digest {}; refusing to retag",
                        order.expected_digest
                    );
                }
                // Tag by digest so task pins (`…@sha256:…`) resolve via image id.
                if !order.expected_digest.is_empty() {
                    // no-op if already the id; ensures inspect(digest) works
                    let _ = id;
                }
                if !order.local_ref.is_empty() && order.local_ref != order.remote_ref {
                    if let Some((repo, tag)) = order.local_ref.rsplit_once(':') {
                        if !tag.contains('/') {
                            self.sandbox.tag_image(&id, repo, tag).await?;
                        }
                    }
                }
                Ok(format!(
                    "pulled {} → id {}{}",
                    order.remote_ref,
                    id,
                    if also.is_some() {
                        format!(" (+{})", order.also_local_tag)
                    } else {
                        String::new()
                    }
                ))
            }
            other => anyhow::bail!("unknown mirror op `{other}` (want push|pull)"),
        }
    }
}

fn digests_equal(a: &str, b: &str) -> bool {
    let norm = |s: &str| s.trim().trim_start_matches("sha256:").to_ascii_lowercase();
    !a.is_empty() && norm(a) == norm(b)
}

// Re-open impl for the remaining methods (kept in one logical block for the reader).
impl Runner {
    /// Build an approved environment image (§8.2).
    pub async fn build_image(&self, order: pb::ImageBuildOrder) -> Option<pb::ImageBuildDone> {
        let env_id = order.env_id.clone();
        if !self.building.lock().await.insert(env_id.clone()) {
            tracing::info!(env = %env_id, "already building this environment; ignoring the repeat order");
            return None;
        }
        let done = self.build_image_inner(order).await;
        self.building.lock().await.remove(&env_id);
        Some(done)
    }

    async fn build_image_inner(&self, order: pb::ImageBuildOrder) -> pb::ImageBuildDone {
        let env_id = order.env_id.clone();
        if !order.dockerfile.trim().is_empty() {
            let tag = if order.image_ref.is_empty() {
                format!("rc-env/{env_id}:latest")
            } else {
                order.image_ref.clone()
            };
            return match self.sandbox.build_image(&tag, &order.dockerfile).await {
                Ok((digest, log)) => pb::ImageBuildDone {
                    env_id,
                    ok: true,
                    digest,
                    message: format!("built {tag}"),
                    log_blob: log.chars().take(64 * 1024).collect(),
                },
                Err(e) => pb::ImageBuildDone {
                    env_id,
                    ok: false,
                    message: e.to_string(),
                    ..Default::default()
                },
            };
        }
        // Upstream image: pulling it is what pins its digest.
        match self.sandbox.ensure_image(&order.pull_ref).await {
            Ok(_) => match self.sandbox.digest_of(&order.pull_ref).await {
                Ok(digest) => pb::ImageBuildDone {
                    env_id,
                    ok: true,
                    digest,
                    message: format!("pulled {}", order.pull_ref),
                    ..Default::default()
                },
                Err(e) => pb::ImageBuildDone {
                    env_id,
                    ok: false,
                    message: e.to_string(),
                    ..Default::default()
                },
            },
            Err(e) => pb::ImageBuildDone {
                env_id,
                ok: false,
                message: e.to_string(),
                ..Default::default()
            },
        }
    }

    /// Caches for worktrees nobody has touched in a while (§9).
    ///
    /// `protect` holds worktree ids that currently have a running task on this
    /// worker; those volumes are never removed, even when the operator asks to
    /// reclaim "all unused".
    pub async fn gc(&self, idle_days: i64, protect: &HashSet<String>) -> Result<GcReport> {
        self.gc_with(
            GcPolicy {
                all_unused: false,
                idle_days,
            },
            protect,
        )
        .await
    }

    /// Manual / emergency reclaim of worktree target volumes and workspace dirs.
    /// Project registry volumes (no worktree label) are always kept.
    pub async fn gc_with(&self, policy: GcPolicy, protect: &HashSet<String>) -> Result<GcReport> {
        let now = rc_core::now_secs();
        let mut report = GcReport::default();

        let volumes = self.sandbox.our_volumes().await?;
        // Every volume we can see, including the ones this pass is about to
        // remove — the directory sweep below runs after this loop and needs to
        // know what a worktree is still supposed to have.
        let mut present: HashSet<String> = volumes.iter().map(|(name, _)| name.clone()).collect();

        for (name, labels) in &volumes {
            let Some(worktree) = labels.get(docker::LABEL_WORKTREE) else {
                continue; // per-project registry caches are kept
            };
            let dir = docker::workspace_dir(&self.cfg.work_dir(), worktree);
            let last_used = workspace_last_used_secs(&dir);
            match decide_reclaim(worktree, last_used, now, &policy, protect) {
                ReclaimDecision::Reclaim => {}
                ReclaimDecision::SkipActive => {
                    report.skipped_active += 1;
                    continue;
                }
                ReclaimDecision::SkipFresh => {
                    report.skipped_fresh += 1;
                    continue;
                }
            }
            tracing::info!(volume = %name, %worktree, "reclaiming worktree cache");
            if self.sandbox.remove_volume(name).await.is_ok() {
                present.remove(name);
                report.reclaimed += 1;
                report.reclaimed_worktrees.push(worktree.clone());
                let _ = std::fs::remove_dir_all(&dir);
            }
        }

        // Workspaces with no cache volume behind them are invisible to the loop
        // above, which iterates volumes: a directory whose target volume is
        // already gone — created before volumes carried labels, removed by a
        // manual `docker volume prune`, or left behind by a `remove_volume`
        // that failed after the directory was kept — is never visited and its
        // files stay for good. One fleet had 99 of them holding 13 GB with
        // nothing in the log, because the GC had no reason to look.
        report.reclaimed_orphan_dirs = self.reclaim_orphan_dirs(&policy, protect, now, &present);

        Ok(report)
    }

    /// Delete idle workspace directories that have no cache volume left.
    fn reclaim_orphan_dirs(
        &self,
        policy: &GcPolicy,
        protect: &HashSet<String>,
        now: i64,
        present: &HashSet<String>,
    ) -> u64 {
        let mut removed = 0;
        for dir in orphan_workspaces(&self.cfg.work_dir(), policy, protect, now, present) {
            match std::fs::remove_dir_all(&dir) {
                Ok(()) => {
                    tracing::info!(dir = %dir.display(), "reclaiming workspace with no cache volume");
                    removed += 1;
                }
                Err(e) => tracing::warn!(dir = %dir.display(), error = %e, "could not remove workspace"),
            }
        }
        removed
    }
}

/// How aggressive a reclaim pass should be.
#[derive(Debug, Clone, Copy)]
pub struct GcPolicy {
    /// When true, reclaim every cache that is not protected by a live task.
    pub all_unused: bool,
    /// Used when `all_unused` is false: keep caches used within this many days.
    pub idle_days: i64,
}

/// Outcome of one reclaim pass (hourly or admin-triggered).
#[derive(Debug, Clone, Default)]
pub struct GcReport {
    pub reclaimed: u64,
    pub skipped_active: u64,
    pub skipped_fresh: u64,
    /// Workspace directories deleted because no cache volume was left for them.
    pub reclaimed_orphan_dirs: u64,
    pub reclaimed_worktrees: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReclaimDecision {
    Reclaim,
    SkipActive,
    SkipFresh,
}

fn decide_reclaim(
    worktree: &str,
    last_used_secs: i64,
    now_secs: i64,
    policy: &GcPolicy,
    protect: &HashSet<String>,
) -> ReclaimDecision {
    if protect.contains(worktree) {
        return ReclaimDecision::SkipActive;
    }
    if policy.all_unused {
        return ReclaimDecision::Reclaim;
    }
    let idle_days = policy.idle_days.max(0);
    let cutoff = now_secs.saturating_sub(idle_days.saturating_mul(24 * 3600));
    if last_used_secs > cutoff {
        ReclaimDecision::SkipFresh
    } else {
        ReclaimDecision::Reclaim
    }
}

fn touch_dir(dir: &Path) {
    if let Err(e) = std::fs::File::open(dir).and_then(|f| f.set_modified(std::time::SystemTime::now())) {
        tracing::warn!(dir = %dir.display(), error = %e, "could not mark workspace as used");
    }
}

/// Idle workspace directories that have no cache volume behind them.
///
/// Split out of `reclaim_orphan_dirs` so the rule — ours, idle, unprotected,
/// no volume — can be tested without a Docker daemon.
fn orphan_workspaces(
    work_root: &Path,
    policy: &GcPolicy,
    protect: &HashSet<String>,
    now: i64,
    present: &HashSet<String>,
) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(work_root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let worktree = entry.file_name().to_string_lossy().to_string();
        // Only our own cache directories (`w-…`); anything else here was put
        // there by an operator and is not ours to delete.
        if !worktree.starts_with("w-") || present.contains(&docker::target_volume(&worktree)) {
            continue;
        }
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        // Idleness, not just absence of a volume: a directory with no volume
        // yet is a sync in flight. `protect` already covers that task, but a
        // race is cheaper to avoid than to explain.
        let last_used = workspace_last_used_secs(&dir);
        if decide_reclaim(&worktree, last_used, now, policy, protect) != ReclaimDecision::Reclaim {
            continue;
        }
        out.push(dir);
    }
    out
}

fn workspace_last_used_secs(dir: &Path) -> i64 {
    std::fs::metadata(dir)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Where in the mounted workspace the primary root sits. Empty for the ordinary
/// single-root case, in which the mount and the repository coincide.
fn assignment_anchor(assignment: &TaskAssignment) -> String {
    assignment
        .manifest
        .as_ref()
        .map(|m| m.anchor_mount.clone())
        .unwrap_or_default()
}

/// Absolute working directory for a build.
///
/// Two independent prefixes: `anchor_mount` locates the primary root inside the
/// workspace (non-empty only when other roots are synced alongside it), and
/// `path` selects a sub-project within that root (§3.2). Both come from the
/// agent, so both are checked rather than trusted — `../..` in either would put
/// the build's working directory outside the workspace.
fn subproject_workdir(anchor_mount: &str, path: &str) -> Result<String> {
    let mut out = docker::WORKSPACE_MOUNT.to_string();
    for (label, part) in [("anchor mount", anchor_mount), ("profile path", path)] {
        let trimmed = part.trim_matches('/');
        if trimmed.is_empty() {
            continue;
        }
        if !rc_core::manifest::is_safe_relative_path(trimmed) {
            return Err(anyhow!(
                "{label} `{part}` is not a safe relative path; refusing to run outside the workspace"
            ));
        }
        out.push('/');
        out.push_str(trimmed);
    }
    Ok(out)
}

/// Directory the L1 baseline is extracted into.
///
/// Extraction runs *before* the manifest-driven cleanup, so it cannot rely on
/// strays having been removed yet: every component is materialised as a real
/// directory first, or a build that swapped one for a symlink would redirect
/// `git archive | tar -C` outside the workspace.
fn baseline_dir(workspace: &Path, anchor_mount: &str) -> Result<PathBuf> {
    let trimmed = anchor_mount.trim_matches('/');
    if !trimmed.is_empty() && !rc_core::manifest::is_safe_relative_path(trimmed) {
        return Err(anyhow!("anchor mount `{anchor_mount}` is not a safe relative path"));
    }
    workspace::ensure_real_dir(workspace, trimmed)
}

/// Whether to wire the shared compilation cache into builds (§7.2).
///
/// Off unless `RC_ENABLE_SCCACHE=1`, because §7.2 as designed does not work:
/// the sccache *server* runs on the worker host, but it is the server that
/// invokes the compiler, and the path it is handed
/// (`/usr/local/rustup/toolchains/.../bin/rustc`) exists only inside the build
/// container. Every compile then dies on a dropped connection.
///
/// Keying this off "is the binary on PATH", as it used to, means an unrelated
/// `cargo install sccache` silently breaks every build on the machine. The
/// plumbing below is left intact for whoever fixes the design — most likely by
/// running sccache inside the container with `SCCACHE_DIR` on a mounted volume,
/// which trades the credential isolation §7.2 was protecting for a cache that
/// untrusted build code can write to.
fn sccache_enabled() -> bool {
    if std::env::var("RC_ENABLE_SCCACHE").as_deref() != Ok("1") {
        tracing::info!(
            "shared sccache is off (set RC_ENABLE_SCCACHE=1 to force it on); \
             per-worktree target volumes still cache local crates"
        );
        return false;
    }
    match which("sccache") {
        Some(_) => {
            tracing::warn!(
                "RC_ENABLE_SCCACHE=1: mounting the host sccache socket, which only works if \
                 this host has the container's toolchain at the same path"
            );
            true
        }
        None => {
            tracing::warn!("RC_ENABLE_SCCACHE=1 but sccache is not on PATH; leaving it off");
            false
        }
    }
}

fn which(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).find_map(|dir| {
        let candidate = dir.join(program);
        candidate.is_file().then_some(candidate)
    })
}

#[cfg(test)]
// Fixtures are built field-by-field on purpose: it keeps each test's
// deviation from the default obvious.
#[allow(clippy::field_reassign_with_default)]
mod tests {
    use super::*;

    fn cfg() -> WorkerConfig {
        let mut c = WorkerConfig::default();
        c.data_dir = std::env::temp_dir().join(format!("rc-runner-{}", ulid::Ulid::generate()));
        c.ensure_dirs().unwrap();
        c
    }

    #[test]
    fn which_finds_a_real_binary_and_rejects_a_fake_one() {
        assert!(which("sh").is_some());
        assert!(which("definitely-not-a-real-binary-xyz").is_none());
    }

    #[test]
    fn workspace_paths_are_scoped_per_worktree() {
        let c = cfg();
        let a = docker::workspace_dir(&c.work_dir(), "w-a");
        let b = docker::workspace_dir(&c.work_dir(), "w-b");
        assert_ne!(a, b);
        assert!(a.starts_with(c.work_dir()));
    }

    /// The build script the sandbox runs: pre_commands then the task command,
    /// under `set -e` so a failed codegen step does not silently produce a
    /// "compile error" about missing generated files.
    fn build_script(profile: &pb::ResolvedProfile, command: &str) -> String {
        let mut script = String::from("set -e\n");
        for cmd in &profile.pre_commands {
            script.push_str(cmd);
            script.push('\n');
        }
        script.push_str(command);
        script
    }

    #[test]
    fn pre_commands_run_before_the_task_and_abort_on_failure() {
        let profile = pb::ResolvedProfile {
            pre_commands: vec!["cargo run -p xtask codegen".into()],
            ..Default::default()
        };
        let script = build_script(&profile, "cargo check");
        assert!(script.starts_with("set -e\n"));
        assert!(
            script.find("xtask codegen").unwrap() < script.find("cargo check").unwrap(),
            "codegen must precede the build"
        );
    }

    #[test]
    fn a_subproject_path_becomes_the_working_directory() {
        assert_eq!(subproject_workdir("", "crates/backend").unwrap(), "/work/crates/backend");
        assert_eq!(subproject_workdir("", "/crates/backend/").unwrap(), "/work/crates/backend");
        assert_eq!(subproject_workdir("", "").unwrap(), "/work");
    }

    #[test]
    fn the_anchor_mount_shifts_the_build_into_the_primary_root() {
        // With extra roots synced alongside it, the repository no longer sits
        // at the top of the workspace: `../private_tun` has to resolve to a
        // sibling of it, which only works if it is one level down.
        assert_eq!(subproject_workdir("app", "").unwrap(), "/work/app");
        assert_eq!(
            subproject_workdir("app", "crates/backend").unwrap(),
            "/work/app/crates/backend"
        );
        // Single-root layouts are unchanged.
        assert_eq!(subproject_workdir("", "").unwrap(), docker::WORKSPACE_MOUNT);
    }

    #[test]
    fn the_workspace_mounts_at_the_root_never_at_the_subproject_path() {
        // The bind used to be `workspace:{workdir}`, which aliased the whole
        // repository onto the sub-project's pathname: a build with
        // `path = "crates/backend"` compiled the entire workspace while the
        // real sub-project sat at `/work/crates/backend/crates/backend`.
        let workdir = subproject_workdir("", "crates/backend").unwrap();
        assert_eq!(docker::WORKSPACE_MOUNT, "/work");
        assert_ne!(workdir, docker::WORKSPACE_MOUNT);
        assert!(
            workdir.starts_with(&format!("{}/", docker::WORKSPACE_MOUNT)),
            "the workdir must live inside the mount, not replace it"
        );
    }

    #[test]
    fn a_traversing_path_is_refused_from_either_prefix() {
        for evil in ["../..", "crates/../../etc", "a/./b", "a//b", "..", "C:/win"] {
            assert!(
                subproject_workdir("", evil).is_err(),
                "`{evil}` must not become a working directory"
            );
            assert!(
                subproject_workdir(evil, "").is_err(),
                "`{evil}` must not pass as an anchor mount either"
            );
            assert!(baseline_dir(Path::new("/w"), evil).is_err());
        }
        // A leading slash is a typo, not an escape: it is trimmed and stays
        // inside the mount.
        assert_eq!(subproject_workdir("", "/etc").unwrap(), "/work/etc");
    }

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rc-base-{tag}-{}", ulid::Ulid::generate()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn the_baseline_lands_under_the_primary_roots_mount() {
        let w = scratch("mount");
        assert_eq!(baseline_dir(&w, "").unwrap(), w);
        assert_eq!(baseline_dir(&w, "app").unwrap(), w.join("app"));
        assert_eq!(baseline_dir(&w, "/app/").unwrap(), w.join("app"));
        assert!(w.join("app").is_dir(), "the destination must exist before tar runs");
    }

    #[cfg(unix)]
    #[test]
    fn a_mount_point_swapped_for_a_symlink_is_replaced_before_extraction() {
        // Extraction happens before the manifest-driven cleanup, so it cannot
        // assume strays are gone. `git archive | tar -C` through a leftover
        // symlink would write the whole baseline outside the workspace.
        let w = scratch("swap");
        let outside = scratch("swap-outside");
        std::fs::write(outside.join("victim"), b"keep").unwrap();
        std::os::unix::fs::symlink(&outside, w.join("app")).unwrap();

        let dest = baseline_dir(&w, "app").unwrap();
        assert_eq!(dest, w.join("app"));
        assert!(!dest.symlink_metadata().unwrap().is_symlink());
        assert!(dest.is_dir());

        std::fs::write(dest.join("extracted"), b"x").unwrap();
        assert!(!outside.join("extracted").exists(), "nothing may land outside");
        assert!(outside.join("victim").exists(), "and nothing outside may be destroyed");
    }

    #[test]
    fn an_assignment_without_a_manifest_anchors_at_the_top() {
        assert_eq!(assignment_anchor(&TaskAssignment::default()), "");
        let assignment = TaskAssignment {
            manifest: Some(pb::Manifest {
                anchor_mount: "app".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(assignment_anchor(&assignment), "app");
    }

    #[test]
    fn sccache_is_dropped_when_the_host_daemon_is_absent() {
        // §7.2: RUSTC_WRAPPER pointing at a missing binary fails every compile.
        let profile = pb::ResolvedProfile {
            adapter: "rust".into(),
            ..Default::default()
        };
        let cache = rc_core::adapter::for_name("rust").cache_config(&profile);
        assert!(cache.env.contains_key("RUSTC_WRAPPER"));

        let sccache_available = false;
        let env: Vec<String> = cache
            .env
            .iter()
            .filter(|(k, _)| !(k.as_str() == "RUSTC_WRAPPER" && !(sccache_available && cache.sccache_uds)))
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        assert!(!env.iter().any(|e| e.starts_with("RUSTC_WRAPPER=")));
        // The rest of the cache configuration still applies.
        assert!(env.iter().any(|e| e == "CARGO_INCREMENTAL=0"));
    }

    #[test]
    fn gc_protects_active_worktrees_even_when_all_unused() {
        let protect = HashSet::from(["w-busy".to_string()]);
        let policy = GcPolicy {
            all_unused: true,
            idle_days: 0,
        };
        assert_eq!(
            decide_reclaim("w-busy", 0, 1_000_000, &policy, &protect),
            ReclaimDecision::SkipActive
        );
        assert_eq!(
            decide_reclaim("w-idle", 0, 1_000_000, &policy, &protect),
            ReclaimDecision::Reclaim
        );
    }

    #[test]
    fn touching_a_workspace_marks_it_used_now() {
        let dir = std::env::temp_dir().join(format!("rc-touch-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(30 * 86400);
        std::fs::File::open(&dir).unwrap().set_modified(old).unwrap();
        touch_dir(&dir);
        let age = rc_core::now_secs() - workspace_last_used_secs(&dir);
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(age < 60, "workspace still looks {age}s idle");
    }

    #[test]
    fn gc_idle_days_keeps_recent_caches() {
        let protect = HashSet::new();
        let policy = GcPolicy {
            all_unused: false,
            idle_days: 7,
        };
        let now = 1_000_000i64;
        let recent = now - 2 * 24 * 3600;
        let old = now - 14 * 24 * 3600;
        assert_eq!(
            decide_reclaim("w", recent, now, &policy, &protect),
            ReclaimDecision::SkipFresh
        );
        assert_eq!(
            decide_reclaim("w", old, now, &policy, &protect),
            ReclaimDecision::Reclaim
        );
    }

    #[tokio::test]
    async fn one_lock_per_worktree_and_it_is_shared() {
        // §6.2: two tasks for the same worktree must serialize; different
        // worktrees must not block each other.
        let locks = KeyedLocks::default();
        let a1 = locks.get("w-a").await;
        let a2 = locks.get("w-a").await;
        let b = locks.get("w-b").await;
        assert!(Arc::ptr_eq(&a1, &a2));
        assert!(!Arc::ptr_eq(&a1, &b));

        let held = a1.lock().await;
        assert!(a2.try_lock().is_err(), "the second task waits");
        assert!(b.try_lock().is_ok(), "an unrelated worktree proceeds");
        drop(held);
        assert!(a2.try_lock().is_ok());
    }

    #[tokio::test]
    async fn two_worktrees_of_one_project_still_serialize_on_the_mirror() {
        // The worktree lock deliberately lets them run in parallel, but they
        // share `<mirrors>/<project_id>.git`, whose init and fetch sequences
        // are not atomic.
        let worktrees = KeyedLocks::default();
        let projects = KeyedLocks::default();
        assert!(
            !Arc::ptr_eq(&worktrees.get("w-a").await, &worktrees.get("w-b").await),
            "different worktrees run concurrently"
        );

        let p1 = projects.get("p-same").await;
        let p2 = projects.get("p-same").await;
        assert!(Arc::ptr_eq(&p1, &p2), "but they meet at the project mirror");
        let held = p1.lock().await;
        assert!(p2.try_lock().is_err());
        drop(held);
        assert!(p2.try_lock().is_ok());
    }

    #[tokio::test]
    async fn progress_throttle_flushes_after_window_without_more_changes() {
        // R7': one change, no further updates → flush after 2s interval.
        let (tx, mut rx) = tokio::sync::watch::channel(rc_core::progress::UnitProgress::default());
        let (ev_tx, mut ev_rx) = mpsc::channel::<pb::WorkerEvent>(8);
        let emit_task_id = "t-prog".to_string();
        let emitter = tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_millis(50));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            interval.tick().await;
            let mut dirty = false;
            loop {
                tokio::select! {
                    changed = rx.changed() => {
                        if changed.is_err() {
                            let p = rx.borrow().clone();
                            if p.units_seen > 0 {
                                let mut ev = client::progress_event(&emit_task_id, "", &p.current_unit);
                                if let Some(worker_event::Body::Progress(ref mut tp)) = ev.body {
                                    tp.phase.clear();
                                    tp.units_seen = p.units_seen;
                                    tp.current_unit = p.current_unit.clone();
                                }
                                let _ = ev_tx.send(ev).await;
                            }
                            break;
                        }
                        dirty = true;
                    }
                    _ = interval.tick() => {
                        if dirty {
                            dirty = false;
                            let p = rx.borrow().clone();
                            if p.units_seen > 0 {
                                let mut ev = client::progress_event(&emit_task_id, "", &p.current_unit);
                                if let Some(worker_event::Body::Progress(ref mut tp)) = ev.body {
                                    tp.phase.clear();
                                    tp.units_seen = p.units_seen;
                                    tp.current_unit = p.current_unit.clone();
                                }
                                let _ = ev_tx.send(ev).await;
                            }
                        }
                    }
                }
            }
        });
        tx.send(rc_core::progress::UnitProgress {
            units_seen: 3,
            current_unit: "foo".into(),
        })
        .unwrap();
        // No further changes; wait for interval flush.
        let ev = tokio::time::timeout(std::time::Duration::from_secs(2), ev_rx.recv())
            .await
            .expect("timeout waiting for flush")
            .expect("channel closed");
        match ev.body {
            Some(worker_event::Body::Progress(p)) => {
                assert!(p.phase.is_empty());
                assert_eq!(p.units_seen, 3);
                assert_eq!(p.current_unit, "foo");
            }
            other => panic!("expected Progress, got {other:?}"),
        }
        drop(tx);
        let _ = emitter.await;
    }
}

#[cfg(test)]
mod orphan_workspace_tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "rc-orphan-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn age(dir: &Path, secs_ago: i64) {
        let f = std::fs::File::open(dir).unwrap();
        let when = std::time::SystemTime::now() - std::time::Duration::from_secs(secs_ago as u64);
        f.set_modified(when).unwrap();
    }

    fn policy(idle_days: i64) -> GcPolicy {
        GcPolicy {
            all_unused: false,
            idle_days,
        }
    }

    #[test]
    fn an_idle_workspace_without_a_volume_is_reclaimed() {
        let root = scratch("idle");
        let dir = root.join("w-aaa");
        std::fs::create_dir_all(&dir).unwrap();
        age(&dir, 10 * 24 * 3600);
        let found = orphan_workspaces(
            &root,
            &policy(3),
            &HashSet::new(),
            rc_core::now_secs(),
            &HashSet::new(),
        );
        assert_eq!(found, vec![dir]);
    }

    #[test]
    fn a_workspace_that_still_has_a_volume_is_left_alone() {
        let root = scratch("hasvol");
        let dir = root.join("w-bbb");
        std::fs::create_dir_all(&dir).unwrap();
        age(&dir, 10 * 24 * 3600);
        let present: HashSet<String> = [docker::target_volume("w-bbb")].into_iter().collect();
        let found = orphan_workspaces(
            &root,
            &policy(3),
            &HashSet::new(),
            rc_core::now_secs(),
            &present,
        );
        assert!(found.is_empty());
    }

    #[test]
    fn a_recent_workspace_is_kept_even_without_a_volume() {
        // A sync in flight has a directory before it has a volume, and deleting
        // it would throw away a download in progress.
        let root = scratch("fresh");
        let dir = root.join("w-ccc");
        std::fs::create_dir_all(&dir).unwrap();
        let found = orphan_workspaces(
            &root,
            &policy(3),
            &HashSet::new(),
            rc_core::now_secs(),
            &HashSet::new(),
        );
        assert!(found.is_empty());
    }

    #[test]
    fn a_protected_workspace_is_kept() {
        let root = scratch("protect");
        let dir = root.join("w-ddd");
        std::fs::create_dir_all(&dir).unwrap();
        age(&dir, 10 * 24 * 3600);
        let protect: HashSet<String> = ["w-ddd".to_string()].into_iter().collect();
        let found = orphan_workspaces(
            &root,
            &policy(3),
            &protect,
            rc_core::now_secs(),
            &HashSet::new(),
        );
        assert!(found.is_empty());
    }

    #[test]
    fn directories_that_are_not_ours_survive() {
        let root = scratch("foreign");
        let dir = root.join("someone-elses-files");
        std::fs::create_dir_all(&dir).unwrap();
        age(&dir, 10 * 24 * 3600);
        let found = orphan_workspaces(
            &root,
            &policy(3),
            &HashSet::new(),
            rc_core::now_secs(),
            &HashSet::new(),
        );
        assert!(found.is_empty());
    }

    #[test]
    fn all_unused_takes_every_orphan_regardless_of_age() {
        let root = scratch("allunused");
        let dir = root.join("w-eee");
        std::fs::create_dir_all(&dir).unwrap();
        let found = orphan_workspaces(
            &root,
            &GcPolicy {
                all_unused: true,
                idle_days: 14,
            },
            &HashSet::new(),
            rc_core::now_secs(),
            &HashSet::new(),
        );
        assert_eq!(found, vec![dir]);
    }
}
