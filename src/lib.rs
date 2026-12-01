pub mod config;
pub mod engine;
pub mod git;
pub mod gpu;
pub mod image;
pub mod init;
mod jcode;
pub mod paths;
pub mod skills;
pub mod state;

use anyhow::{Context, Result, bail};
use chrono::Utc;
use config::{
    Config, GitCredentialDelivery, GitRepositoryOperation, ResolvedGitAuthor, ResolvedRepository,
};
#[cfg(not(test))]
use engine::DockerEngine;
use engine::{ContainerSpec, Engine};
#[cfg(test)]
use tests::TestDockerEngine as DockerEngine;
#[cfg(test)]
#[allow(non_upper_case_globals)]
const DockerEngine: tests::TestDockerEngine = tests::TestDockerEngine::Real;
use git::{Git, Upstream};
use image::ImageManager;
use paths::{JboxPaths, safe_target};
use state::{
    BrokeredActionPlan, RepoState, Session, SessionState, StateStore, SyncProgress,
    SyncRepositoryProgress, SyncStage,
};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::{io, io::IsTerminal, io::Write};

pub const JCODE_SOCKET: &str = "/home/jbox/.local/share/jcode/jbox.sock";

pub struct App {
    pub paths: JboxPaths,
    pub state: StateStore,
    git: Git,
    engine: DockerEngine,
}

/// Keep the TTL watcher alive after a fresh launch or a reboot-time reconnect
/// of a stopped guest. Running guests already have the watcher from launch.
pub fn start_expiry_watch() -> Result<()> {
    Command::new(std::env::current_exe()?)
        .arg("watch-expiry")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}

/// Explicit opt-ins for accepting work that is not a simple clean,
/// fast-forward snapshot. Every mode is off by default so normal acceptance
/// remains non-destructive.
#[derive(Debug, Clone, Copy, Default)]
pub struct AcceptOptions {
    /// Commit visible generated-worktree changes before accepting them.
    pub checkpoint: bool,
    /// Temporarily stash dirty host files and reapply them after acceptance.
    pub stash_host: bool,
    /// Merge, rather than fast-forward, a guest snapshot into a diverged host branch.
    pub merge: bool,
}

/// Controls project-wide synchronization. The normal mode deliberately asks
/// separately before local history changes and before any remote push.
#[derive(Debug, Clone, Copy, Default)]
pub struct SyncOptions {
    pub dry_run: bool,
    pub checkpoint: bool,
    pub yes: bool,
    pub continue_sync: bool,
    pub abort: bool,
}

/// Values that differ between a new guest and restarting a retained session.
/// Grouping them prevents the container construction interface from growing
/// as restart-specific behavior is added.
struct SessionLaunch {
    image: String,
    ssh_host: String,
}

fn beads_workspace_count(repos: &[RepoState]) -> usize {
    repos
        .iter()
        .filter(|repo| repo.worktree.join(".beads/issues.jsonl").is_file())
        .count()
}

impl App {
    pub fn open() -> Result<Self> {
        let paths = JboxPaths::discover()?;
        paths.ensure()?;
        Ok(Self {
            state: StateStore::new(paths.clone()),
            paths,
            git: Git,
            engine: DockerEngine,
        })
    }

    pub fn doctor(&self) -> Result<()> {
        println!("jbox state: {}", self.paths.data.display());
        println!(
            "KVM: {}",
            if Path::new("/dev/kvm").exists() {
                "available"
            } else {
                "missing"
            }
        );
        println!(
            "VSOCK: {}",
            if Path::new("/dev/vhost-vsock").exists() {
                "available"
            } else {
                "missing: run `jbox prime`"
            }
        );
        println!("{}", gpu::diagnostics());
        let vhost_net = module_loaded("vhost_net");
        println!(
            "Kata guest networking: {}",
            if vhost_net {
                "vhost_net loaded"
            } else {
                "vhost_net missing: run `jbox prime`"
            }
        );
        match self.engine.check() {
            Ok(()) => println!("Docker + Kata runtime: ready"),
            Err(error) => {
                println!("Docker + Kata runtime: unavailable");
                println!("  {error:#}");
                println!(
                    "  Install Kata, register it as Docker's `kata` OCI runtime, then run `docker info`."
                );
            }
        }
        println!(
            "Network: Docker bridge grants Internet access but cannot enforce host/LAN denial by itself. Apply host firewall policy before treating this boundary as strict."
        );
        Ok(())
    }

    /// Load the Kata VSOCK and guest-networking modules for the current boot.
    /// This deliberately has no persistence side effects under `/etc`.
    pub fn prime(&self) -> Result<()> {
        println!("Loading Kata VSOCK and guest-networking modules for this boot...");
        let is_root = current_euid_is_root()?;
        for module in ["vhost_vsock", "vhost_net"] {
            let status = prime_module_command(is_root, module)
                .status()
                .context("could not invoke modprobe; install sudo or run this command as root")?;
            if !status.success() {
                bail!(
                    "could not load Kata module `{module}`; run `sudo modprobe {module}` and inspect the error above"
                );
            }
        }
        if !Path::new("/dev/vhost-vsock").exists() || !module_loaded("vhost_net") {
            bail!(
                "Kata networking modules did not become available after modprobe; inspect `dmesg` and run `jbox doctor`"
            );
        }
        println!(
            "Kata networking modules are ready for this boot. To load them after every reboot, add `vhost_vsock` and `vhost_net` to a root-owned /etc/modules-load.d configuration."
        );
        self.doctor()
    }

    /// Prompt before a session starts when required Kata modules are missing.
    /// Batch invocations never run sudo implicitly.
    fn offer_priming_if_needed(&self, internet: bool) -> Result<()> {
        let missing = missing_prime_requirements(
            internet,
            Path::new("/dev/vhost-vsock").exists(),
            module_loaded("vhost_net"),
        );
        if missing.is_empty() {
            return Ok(());
        }
        let missing = missing.join(" and ");
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            bail!(
                "cannot start a Jbox guest: {missing} is unavailable. Run `jbox prime` in an interactive terminal, then retry"
            );
        }
        println!("Jbox needs {missing} before it can start this guest.");
        print!("Run `jbox prime` now? [y/N]: ");
        io::stdout().flush()?;
        let mut confirmed = String::new();
        io::stdin().read_line(&mut confirmed)?;
        if !prime_confirmation(&confirmed) {
            bail!(
                "Jbox startup cancelled before creating session state. Run `jbox prime` and retry when ready"
            );
        }
        self.prime()
    }

    /// Create missing project-local configuration artifacts. Existing files
    /// are deliberately never replaced.
    pub fn init(&self, input: &Path, tools: &[String]) -> Result<()> {
        let project = Config::repository_root(input)?;
        let config = project.join(".jbox.toml");
        let created_config = !config.exists();
        if config.exists() && !config.is_file() {
            bail!("{} exists but is not a file", config.display());
        }
        for tool in tools {
            if !valid_apt_package(tool) {
                bail!(
                    "invalid --tool `{tool}`: use a simple Debian package name containing only lowercase letters, digits, `+`, `.`, or `-`"
                );
            }
        }

        // A Dockerfile only affects a session when the configuration selects
        // it. Existing configs produced before `jbox init` grew image support
        // often lack an image table, so extend those files without rewriting
        // their comments or unrelated choices. An existing `[image]` table is
        // intentional configuration and must be resolved by its author.
        let add_default_dockerfile_config = if created_config {
            false
        } else {
            match image_dockerfile_setting(&config)? {
                ImageDockerfileSetting::MissingImageTable => true,
                ImageDockerfileSetting::Configured => false,
                ImageDockerfileSetting::MissingDockerfile => bail!(
                    "{} has an [image] table without `dockerfile`; set `dockerfile = \".jbox/Dockerfile\"` before running `jbox init`",
                    config.display()
                ),
            }
        };

        let dockerfile = project.join(".jbox/Dockerfile");
        let created_dockerfile = !dockerfile.exists();
        if dockerfile.exists() && !dockerfile.is_file() {
            bail!("{} exists but is not a file", dockerfile.display());
        }
        if dockerfile.exists() && !tools.is_empty() {
            bail!(
                "{} already exists; add packages there rather than overwriting it",
                dockerfile.display()
            );
        }
        if created_dockerfile {
            std::fs::create_dir_all(
                dockerfile
                    .parent()
                    .context("template Dockerfile has no parent directory")?,
            )?;
            std::fs::write(&dockerfile, init_dockerfile(tools))?;
        }
        if created_config {
            std::fs::write(&config, init::default_config()?)?;
            println!("created {}", config.display());
        } else {
            println!("using existing {}", config.display());
            if add_default_dockerfile_config {
                append_default_dockerfile_config(&config)?;
                println!(
                    "added [image].dockerfile = \".jbox/Dockerfile\" to {}",
                    config.display()
                );
            }
        }
        if !created_dockerfile {
            println!("using existing {}", dockerfile.display());
        } else if tools.is_empty() {
            println!(
                "created {}. Add Debian packages with a RUN instruction, then jbox rebuilds the image when it changes.",
                dockerfile.display()
            );
        } else {
            println!(
                "created {} with: {}",
                dockerfile.display(),
                tools.join(", ")
            );
        }
        Ok(())
    }

    /// Create a session from `HEAD`, optionally layering a session-local copy
    /// of the host's visible working tree on top. The source checkout is never
    /// changed by either path.
    pub fn create(
        &self,
        input: &Path,
        include_host_changes: bool,
        launch_directory: &Path,
    ) -> Result<String> {
        let launch_directory = launch_directory.canonicalize().with_context(|| {
            format!(
                "cannot resolve launch directory {}",
                launch_directory.display()
            )
        })?;
        let (config, primary) = Config::load(input)?;
        engine::validate_ssh_network(&config.network)?;
        let git_author = config.git.author.resolve()?;
        if git_author.name.is_none() || git_author.email.is_none() {
            println!(
                "Guest Git author is incomplete. Set host `git config --global user.name` and `user.email`, or override [git.author] in .jbox.toml."
            );
        }
        let session_id = state::new_session_id();

        let mut resolved = vec![ResolvedRepository {
            source: primary.clone(),
            mount: config.workspace.mount.clone(),
            name: config.project_name(&primary),
        }];
        resolved.extend(config.resolve_repositories(&primary)?);
        config.validate_repositories(&resolved)?;
        self.engine.check()?;
        self.offer_priming_if_needed(config.network.internet)?;

        // Fetch through the host's GitHub CLI, including its keyring, before
        // creating worktrees or launching a guest. Only installed skill files
        // enter the session, never the credentials used to retrieve them.
        let prepared_skills = if config.jcode.skills.is_empty() {
            None
        } else {
            let prepared = tempfile::Builder::new()
                .prefix("skill-preparation-")
                .tempdir_in(&self.paths.sessions)?;
            skills::stage(&config.jcode.skills, &prepared.path().join("agents"))?;
            Some(prepared)
        };

        if config.git.network && config.git.credentials == "jbox" {
            self.paths.ensure_credentials()?;
        }
        if let Some(report) = self.ensure_configured_guest_github_profile(&config)? {
            println!(
                "{} GitHub CLI profile `{}` for this scoped guest session.",
                if report.source == report.destination {
                    "verified retained"
                } else {
                    "imported"
                },
                report.account
            );
        }
        let image = ImageManager::new(&self.paths).ensure(&config, &primary)?;
        let ssh_host = self.next_ssh_host(&session_id)?;
        let session_dir = self.paths.sessions.join(&session_id);
        if let Some(prepared) = prepared_skills {
            let runtime = session_dir.join("runtime");
            std::fs::create_dir_all(&runtime)?;
            std::fs::rename(prepared.path().join("agents"), runtime.join("agents"))?;
        }
        let worktrees = session_dir.join("worktrees");
        std::fs::create_dir_all(&worktrees)?;

        // Materialize every source snapshot before constructing guest
        // worktrees. This is deliberately an opt-in operation: normal Jbox
        // sessions retain their reproducible HEAD-only behavior.
        let snapshots = if include_host_changes {
            let snapshot_dir = session_dir.join("runtime/host-change-snapshots");
            let mut snapshots = Vec::with_capacity(resolved.len());
            for repo in &resolved {
                let snapshot = snapshot_dir.join(format!("{}.patch", repo.name));
                match self.git.snapshot_host_changes(&repo.source, &snapshot) {
                    Ok(true) => snapshots.push(Some(snapshot)),
                    Ok(false) => snapshots.push(None),
                    Err(error) => {
                        let error = error.context(format!(
                            "could not snapshot uncommitted host changes for {}",
                            repo.source.display()
                        ));
                        return Err(self.rollback_failed_launch(&session_dir, &[], error));
                    }
                }
            }
            snapshots
        } else {
            vec![None; resolved.len()]
        };

        let mut repos: Vec<RepoState> = Vec::with_capacity(resolved.len());
        for (repo, snapshot) in resolved.iter().zip(snapshots.iter()) {
            let worktree = worktrees.join(&repo.name);
            let created = match self
                .git
                .add_worktree(&repo.source, &worktree, &session_id, &repo.name)
                .with_context(|| format!("could not create worktree for {}", repo.source.display()))
            {
                Ok(created) => created,
                Err(error) => {
                    // A failed `git worktree add` may still have registered
                    // or populated the path. Force-cleaning it is safe: it is
                    // a fresh path inside this session's storage.
                    let mut owned = repos.clone();
                    if worktree.exists() {
                        owned.push(RepoState {
                            name: repo.name.clone(),
                            source: repo.source.clone(),
                            worktree: worktree.clone(),
                            mount: repo.mount.clone(),
                            branch: String::new(),
                            base_commit: String::new(),
                            host_gitfile: PathBuf::new(),
                            beads_snapshot: None,
                            beads_bootstrap: Vec::new(),
                        });
                    }
                    return Err(self.rollback_failed_launch(&session_dir, &owned, error));
                }
            };
            println!(
                "{}: sandbox branch {} starts at {}",
                repo.name, created.branch, created.commit
            );
            let host_gitfile = session_dir
                .join("host-gitfiles")
                .join(format!("{}.git", repo.name));
            // Every later failure for this repository rolls back the fresh
            // worktree together with those created before it. Metadata
            // restoration is a no-op until isolation has swapped `.git`.
            let provisional = RepoState {
                name: repo.name.clone(),
                source: repo.source.clone(),
                worktree: worktree.clone(),
                mount: repo.mount.clone(),
                branch: created.branch.clone(),
                base_commit: created.commit.clone(),
                host_gitfile: host_gitfile.clone(),
                beads_snapshot: None,
                beads_bootstrap: Vec::new(),
            };
            let rollback_with_current = |error: anyhow::Error| {
                let mut owned = repos.clone();
                owned.push(provisional.clone());
                self.rollback_failed_launch(&session_dir, &owned, error)
            };
            if let Err(error) = self.git.isolate_guest_metadata(
                &repo.source,
                &worktree,
                &created.branch,
                &created.commit,
                &host_gitfile,
                &git_author,
            ) {
                return Err(rollback_with_current(
                    error.context("could not prepare isolated guest Git metadata"),
                ));
            }
            if let Some(snapshot) = snapshot
                && let Err(error) = self.git.apply_host_changes(&worktree, snapshot)
            {
                let error = error.context(format!(
                    "could not apply the host-change snapshot to generated worktree {}",
                    worktree.display()
                ));
                return Err(rollback_with_current(error));
            }
            if snapshot.is_some() {
                println!(
                    "{}: included uncommitted host changes in sandbox",
                    repo.name
                );
            }
            // `isolate_guest_metadata` hard-resets the generated worktree to
            // its session base. Snapshot Beads *after* that reset so a current
            // host export, including uncommitted task updates, reaches the
            // guest rather than being silently reverted to HEAD.
            let beads_snapshot = match self.git.snapshot_beads_export(&repo.source, &worktree) {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    let error = error.context(format!(
                        "could not snapshot Beads task context for {}",
                        repo.source.display()
                    ));
                    return Err(rollback_with_current(error));
                }
            };
            repos.push(RepoState {
                name: repo.name.clone(),
                source: repo.source.clone(),
                worktree,
                mount: repo.mount.clone(),
                branch: created.branch,
                base_commit: created.commit,
                host_gitfile,
                beads_snapshot,
                beads_bootstrap: Vec::new(),
            });
        }

        let ssh = self.paths.session_ssh_dir(&session_id);
        if let Err(error) = self.paths.create_session_ssh(&ssh) {
            let error = error.context("could not create session SSH credentials");
            return Err(self.rollback_failed_launch(&session_dir, &repos, error));
        }
        let ssh_agent_pid = match self.paths.start_session_ssh_agent(&ssh) {
            Ok(pid) => pid,
            Err(error) => return Err(self.rollback_failed_launch(&session_dir, &repos, error)),
        };
        let container_name = format!("jbox-{session_id}");
        let spec = match self.container_spec(
            &config,
            &repos,
            &container_name,
            &ssh,
            SessionLaunch {
                image: image.clone(),
                ssh_host: ssh_host.clone(),
            },
        ) {
            Ok(spec) => spec,
            Err(error) => {
                self.paths.stop_session_ssh_agent(ssh_agent_pid);
                return Err(self.rollback_failed_launch(&session_dir, &repos, error));
            }
        };
        let beads_count = beads_workspace_count(&repos);
        let port = match self.engine.start(&spec) {
            Ok(port) => port,
            Err(error) => {
                self.paths.stop_session_ssh_agent(ssh_agent_pid);
                if error.is::<engine::GuestStartUncertain>() {
                    // A timed-out/failed client does not cancel Docker's
                    // daemon-side request. Even an absent container now could
                    // appear later with these worktrees mounted.
                    return Err(self.preserve_failed_launch(
                        &session_dir,
                        &container_name,
                        "Docker run did not confirm completion and guest creation may still be in flight",
                        error,
                    ));
                }
                // Confirmed client completion can still be followed by an
                // engine cleanup failure. Never force-stop by name here: a
                // collision could belong to an unrelated container. Remove
                // storage only once no container with this name exists.
                return Err(match self.guest_confirmed_absent(&container_name) {
                    Ok(true) => self.rollback_failed_launch(&session_dir, &repos, error),
                    Ok(false) => self.preserve_failed_launch(
                        &session_dir,
                        &container_name,
                        "a container with the guest's name still exists after the failed start",
                        error,
                    ),
                    Err(probe) => self.preserve_failed_launch(
                        &session_dir,
                        &container_name,
                        &format!("guest absence could not be confirmed ({probe:#})"),
                        error,
                    ),
                });
            }
        };
        let known_hosts_tag = match self.paths.trust_session_host(
            &ssh_host,
            &session_id,
            beads_count,
            config.beads.bootstrap_timeout_seconds,
            || self.engine.is_running(&container_name),
        ) {
            Ok(tag) => tag,
            Err(error) => {
                // `engine.start` succeeded, so this launch owns the guest.
                let error = self.ssh_startup_error(&container_name, error);
                self.paths.stop_session_ssh_agent(ssh_agent_pid);
                let stopped = self
                    .engine
                    .stop(&container_name)
                    .and_then(|()| self.guest_confirmed_absent(&container_name));
                return Err(match stopped {
                    Ok(true) => self.rollback_failed_launch(&session_dir, &repos, error),
                    Ok(false) => self.preserve_failed_launch(
                        &session_dir,
                        &container_name,
                        "the guest still exists after removal was requested",
                        error,
                    ),
                    Err(stop) => self.preserve_failed_launch(
                        &session_dir,
                        &container_name,
                        &format!("the guest could not be removed ({stop:#})"),
                        error,
                    ),
                });
            }
        };
        // Capture the host-visible result of trusted bootstrap before a local
        // TUI can connect. Those files are jbox infrastructure, not agent
        // edits, and their exact digests remain the safety boundary.
        for repo in &mut repos {
            repo.beads_bootstrap = self.git.capture_beads_bootstrap(&repo.worktree);
        }

        let now = Utc::now();
        let session = Session {
            version: 1,
            id: session_id.clone(),
            state: SessionState::Running,
            container_name,
            ssh_host: ssh_host.clone(),
            ssh_port: port,
            ssh_agent_pid,
            known_hosts_tag,
            created_at: now,
            last_activity_at: now,
            ttl_seconds: config.resources.ttl_seconds,
            config_path: config.path,
            launch_directory: Some(launch_directory),
            image,
            repos,
            jcode_default_provider: config.jcode.default_provider.clone(),
            jcode_default_model: config.jcode.default_model.clone(),
            git_access_policy: config.git.resolved_access_policy()?,
            brokered_plans: Vec::new(),
            sync: None,
        };
        self.state.save(&session)?;
        println!("jbox session {session_id} is running on {ssh_host}:{port}");
        Ok(session_id)
    }

    /// Provision the one profile explicitly authorized for guest use. This is
    /// called only while creating a new session, never while resuming one.
    fn ensure_configured_guest_github_profile(
        &self,
        config: &Config,
    ) -> Result<Option<paths::GithubCliProfileReport>> {
        let Some(profile) = config.git.guest_passthrough_profile()? else {
            return Ok(None);
        };
        Ok(Some(
            self.paths.ensure_github_cli_profile(&profile.account)?,
        ))
    }

    fn container_spec(
        &self,
        config: &Config,
        repos: &[RepoState],
        name: &str,
        ssh: &Path,
        launch: SessionLaunch,
    ) -> Result<ContainerSpec> {
        let mut mounts = Vec::new();
        let mut environment = vec![(
            "JBOX_BEADS_BOOTSTRAP_TIMEOUT_SECONDS".into(),
            config.beads.bootstrap_timeout_seconds.to_string(),
        )];
        for repo in repos {
            mounts.push((repo.worktree.clone(), safe_target(&repo.mount)?, true));
        }
        // Each worktree contains a jbox-snapshotted `.beads/issues.jsonl` when
        // its source repository uses Beads. The guest imports that portable
        // task context into its own writable Beads database before Jcode
        // starts, never exposing the host database or its locks/secrets.
        let beads_workspaces = repos
            .iter()
            .enumerate()
            .filter(|(_, repo)| repo.worktree.join(".beads/issues.jsonl").is_file())
            .collect::<Vec<_>>();
        if !beads_workspaces.is_empty() {
            environment.push((
                "JBOX_BEADS_WORKSPACE_COUNT".into(),
                beads_workspaces.len().to_string(),
            ));
            for (index, (repo_index, repo)) in beads_workspaces.into_iter().enumerate() {
                environment.push((
                    format!("JBOX_BEADS_WORKSPACE_{index}"),
                    safe_target(&repo.mount)?.to_string_lossy().into_owned(),
                ));
                let prefix = if repo_index == 0 {
                    config.beads.prefix.as_ref().unwrap_or(&repo.name)
                } else {
                    &repo.name
                };
                environment.push((format!("JBOX_BEADS_PREFIX_{index}"), prefix.clone()));
            }
        }
        for mount in &config.mounts {
            mounts.push((
                mount
                    .source_path
                    .clone()
                    .context("configured mount source was not resolved")?,
                safe_target(&mount.target)?,
                mount.writable,
            ));
        }
        if config.jcode.persistent_credentials {
            for (source, target) in self.paths.jcode_credential_mounts()? {
                mounts.push((source, target, true));
            }
        }
        if config.jcode.default_provider.is_some()
            || config.jcode.default_model.is_some()
            || config.jcode.openai_reasoning_effort.is_some()
            || config.jcode.openai_service_tier.is_some()
            || config.jcode.openai_transport.is_some()
        {
            let jcode_config = ssh
                .parent()
                .context("session SSH directory lacks a parent")?
                .join("runtime/jcode-config.toml");
            std::fs::create_dir_all(
                jcode_config
                    .parent()
                    .context("session Jcode configuration has no parent")?,
            )?;
            std::fs::write(&jcode_config, guest_jcode_config(&config.jcode))?;
            std::fs::set_permissions(&jcode_config, std::fs::Permissions::from_mode(0o600))?;
            // This nested, session-owned file mount intentionally overrides
            // only config.toml inside the dedicated credential-home mount.
            // Auth files remain in jbox-owned persistent credential state.
            mounts.push((
                jcode_config,
                PathBuf::from("/home/jbox/.jcode/config.toml"),
                true,
            ));
        }
        // This is deliberately session-scoped rather than credential-scoped.
        // Mounting a jcode external-provider directory beneath ~/.local/share
        // can cause Docker to create its parent directories as root, so the
        // unprivileged guest cannot create the daemon socket without this
        // explicit, jbox-owned runtime mount.
        let runtime = ssh
            .parent()
            .context("session SSH directory lacks a parent")?
            .join("runtime/jcode");
        std::fs::create_dir_all(&runtime)?;
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700))?;
        mounts.push((
            runtime.clone(),
            PathBuf::from("/home/jbox/.local/share/jcode"),
            true,
        ));
        let jcode_session_hook = runtime.join("record-session");
        std::fs::write(&jcode_session_hook, jcode_session_start_hook(repos))?;
        std::fs::set_permissions(&jcode_session_hook, std::fs::Permissions::from_mode(0o700))?;
        let continuity_version = runtime.join("repository-scoped-continuity-v1");
        std::fs::write(&continuity_version, "v1\n")?;
        std::fs::set_permissions(&continuity_version, std::fs::Permissions::from_mode(0o600))?;
        environment.push((
            "JCODE_HOOK_SESSION_START".into(),
            "/home/jbox/.local/share/jcode/record-session".into(),
        ));
        if let Some(instructions) = config.jcode.agent.render_instructions() {
            let agent_instructions = ssh
                .parent()
                .context("session SSH directory lacks a parent")?
                .join("runtime/AGENTS.md");
            std::fs::write(&agent_instructions, instructions.as_bytes())?;
            std::fs::set_permissions(&agent_instructions, std::fs::Permissions::from_mode(0o600))?;
            // Jcode loads ~/AGENTS.md after the project AGENTS.md. Mounting a
            // session file here preserves the generated worktree unchanged.
            mounts.push((
                agent_instructions,
                PathBuf::from("/home/jbox/AGENTS.md"),
                false,
            ));
        }
        if !config.jcode.skills.is_empty() {
            // Reuse the host-prepared session snapshot, including installation
            // metadata. Resume never fetches skills or reads host credentials.
            let agents_dir = ssh
                .parent()
                .context("session SSH directory lacks a parent")?
                .join("runtime/agents");
            if !agents_dir.join("skills").is_dir() {
                bail!(
                    "session skills are missing; launch a new session to stage configured sources"
                );
            }
            mounts.push((agents_dir, PathBuf::from("/home/jbox/.agents"), true));
        }
        if config.git.network && config.git.credentials == "jbox" {
            mounts.push((
                self.paths.credentials.join("git").join("id_ed25519"),
                PathBuf::from("/home/jbox/.ssh/id_ed25519"),
                false,
            ));
        }
        if let Some(profile) = config.git.guest_passthrough_profile()? {
            mounts.push((
                self.paths.github_cli_profile(&profile.account)?,
                PathBuf::from("/home/jbox/.config/gh/hosts.yml"),
                false,
            ));
            environment.push(("JBOX_GITHUB_CLI_CREDENTIALS".into(), "scoped".into()));
            environment.push(("JBOX_GITHUB_CLI_ACCOUNT".into(), profile.account.clone()));
        } else if config.git.credentials == "github-cli" {
            mounts.push((
                self.paths.github_cli_hosts()?,
                PathBuf::from("/home/jbox/.config/gh/hosts.yml"),
                false,
            ));
            environment.push(("JBOX_GITHUB_CLI_CREDENTIALS".into(), "1".into()));
        }
        mounts.push((
            ssh.join("authorized_keys"),
            PathBuf::from("/home/jbox/.ssh/authorized_keys"),
            false,
        ));
        Ok(ContainerSpec {
            name: name.into(),
            image: launch.image,
            mounts,
            cpus: config.resources.cpus,
            memory: config.resources.memory.clone(),
            network: config.network.clone(),
            ssh_host: launch.ssh_host,
            environment,
        })
    }

    pub fn attach(&self, id: &str) -> Result<()> {
        let mut session = self.load_session(id)?;
        let current_directory = std::env::current_dir()
            .context("could not determine the directory for Jbox attachment")?;
        let mount = attachment_mount(&session, &current_directory);
        self.attach_session(&mut session, &mount)
    }

    /// Attach from a repository starts Jcode in the matching selected mount,
    /// rather than always opening the primary repository of a multi-repo VM.
    pub fn attach_from_repository(&self, input: &Path) -> Result<()> {
        let Some((mut session, repo)) =
            self.select_repository_worktree(input, "attach", Some(SessionState::Running))?
        else {
            return Ok(());
        };
        self.attach_session(&mut session, &repo.mount)
    }

    fn attach_session(&self, session: &mut Session, mount: &str) -> Result<()> {
        self.require_running(session)?;
        if self.requires_repository_scoped_jcode_restart(session) {
            bail!(
                "jbox session {} must restart once before repository-scoped Jcode continuity can be used. This retains all worktrees and conversations. Run `jbox stop {}` and then `jbox resume {}` from a participating repository before attaching again",
                session.id,
                session.id,
                session.id
            );
        }
        jcode::ensure_compatible(&self.paths, session)?;
        self.touch(session)?;
        render_jbox_session_chrome(&session.id, mount)?;
        let ssh_socket = self.paths.session_ssh_dir(&session.id).join("agent.sock");
        let last_session = match self.repository_jcode_session_id(session, mount) {
            Some(session_id) => Some(session_id),
            // A legacy multi-repository session had one shared marker, which
            // cannot safely identify the repository that owns its conversation.
            // Retain it on disk but begin a repository-scoped conversation.
            None if session.repos.len() > 1 => {
                if let Some(session_id) = self.paths.legacy_jcode_session_id(&session.id) {
                    println!(
                        "Retaining legacy shared Jcode conversation {session_id}; starting a repository-scoped conversation for {mount}."
                    );
                }
                None
            }
            // The hook is created while building every current session. A
            // missing marker at first attach is expected, and must start a
            // new conversation rather than scanning shared credential state
            // for unrelated historical sessions.
            None if self.paths.has_jcode_session_hook(&session.id) => None,
            None => self.recover_legacy_jcode_session_id(session, mount)?,
        };
        if let Some(session_id) = &last_session {
            println!("Resuming Jcode conversation {session_id}.");
        }
        let args = jcode_attach_args(&session.ssh_host, mount, last_session.as_deref());
        let status = Command::new("jcode")
            .args(args)
            .env("SSH_AUTH_SOCK", ssh_socket)
            .status()
            .context("could not launch local jcode")?;
        if !status.success() {
            bail!("local jcode exited with {status}");
        }
        Ok(())
    }

    fn repository_jcode_session_id(&self, session: &Session, mount: &str) -> Option<String> {
        self.paths
            .last_jcode_session_id(&session.id, mount)
            .or_else(|| {
                // A single repository has no cross-workspace ambiguity, so
                // retain existing continuity until the hook records a scoped
                // marker. A multi-repository legacy marker is never guessed.
                (session.repos.len() == 1)
                    .then(|| self.paths.legacy_jcode_session_id(&session.id))
                    .flatten()
            })
    }

    fn requires_repository_scoped_jcode_restart(&self, session: &Session) -> bool {
        session.repos.len() > 1
            && !self
                .paths
                .has_repository_scoped_jcode_continuity(&session.id)
    }

    /// Sessions created before the session-start hook existed do not have a
    /// host marker. Ask the already-isolated guest for saved conversations
    /// that contain an assistant response, then persist the chosen validated
    /// ID. A single candidate migrates automatically. Multiple candidates are
    /// never guessed because legacy sessions may have accumulated accidental
    /// empty attaches before continuity tracking was introduced.
    fn recover_legacy_jcode_session_id(
        &self,
        session: &Session,
        mount: &str,
    ) -> Result<Option<String>> {
        let config = self.paths.write_ssh_config(session)?;
        let mut child = Command::new("ssh")
            .args(["-F", config.to_str().unwrap(), "jbox", "sh", "-s"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("could not query the guest's legacy Jcode session metadata")?;
        let script = r#"
set -eu
for file in "$HOME"/.jcode/sessions/session_*.json; do
    [ -f "$file" ] || continue
    id=${file##*/}
    id=${id%.json}
    updated=$(sed -n 's/.*"updated_at":"\([^"]*\)".*/\1/p' "$file" | head -n 1)
    [ -n "$updated" ] || continue
    assistants=$(grep -o '"role":"assistant"' "$file" | wc -l | tr -d ' ')
    [ "$assistants" -gt 0 ] || continue
    printf '%s\t%s\n' "$updated" "$id"
done | LC_ALL=C sort -r | head -n 20
"#;
        child
            .stdin
            .as_mut()
            .context("legacy Jcode session query did not open stdin")?
            .write_all(script.as_bytes())?;
        let output = child
            .wait_with_output()
            .context("could not read legacy Jcode session query")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!(
                "could not recover a Jcode conversation for legacy session {}: {}",
                session.id,
                stderr.trim()
            );
        }
        let recovered_output = String::from_utf8(output.stdout)
            .context("legacy Jcode session query returned non-UTF-8 output")?;
        let sessions = recovered_output
            .lines()
            .filter_map(|line| line.split_once('\t'))
            .filter(|(_, id)| JboxPaths::valid_jcode_session_id(id))
            .collect::<Vec<_>>();
        let Some((_, session_id)) = sessions.first() else {
            return Ok(None);
        };
        let session_id = if sessions.len() == 1 {
            *session_id
        } else {
            if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
                bail!(
                    "jbox session {} predates automatic Jcode continuity and has {} saved conversations; run `jbox attach {}` in an interactive terminal to select one",
                    session.id,
                    sessions.len(),
                    session.id
                );
            }
            println!(
                "Jbox session {} predates automatic Jcode continuity. Select the conversation to keep resuming:",
                session.id
            );
            for (index, (updated, id)) in sessions.iter().enumerate() {
                println!("  {}) {}  ({updated})", index + 1, id);
            }
            print!("Select a Jcode conversation (blank cancels): ");
            io::stdout().flush()?;
            let mut selected = String::new();
            io::stdin().read_line(&mut selected)?;
            let selected = selected.trim();
            if selected.is_empty() {
                bail!("attach cancelled. No Jcode conversation was selected.");
            }
            let index: usize = selected
                .parse()
                .context("select a Jcode conversation by its displayed number")?;
            if index == 0 || index > sessions.len() {
                bail!("selection must be between 1 and {}", sessions.len());
            }
            sessions[index - 1].1
        };
        self.paths
            .save_last_jcode_session_id(&session.id, mount, session_id)
            .context("could not save recovered legacy Jcode conversation ID")?;
        println!("Recovered Jcode conversation {session_id} from legacy session state.");
        Ok(Some((*session_id).to_owned()))
    }

    pub fn shell(&self, id: &str) -> Result<()> {
        let mut session = self.load_session(id)?;
        let mount = session.repos[0].mount.clone();
        self.shell_session(&mut session, &mount)
    }

    /// Open a login shell rooted at the repository selected from the host.
    pub fn shell_from_repository(&self, input: &Path) -> Result<()> {
        let Some((mut session, repo)) =
            self.select_repository_worktree(input, "open a shell in", Some(SessionState::Running))?
        else {
            return Ok(());
        };
        self.shell_session(&mut session, &repo.mount)
    }

    fn shell_session(&self, session: &mut Session, mount: &str) -> Result<()> {
        self.require_running(session)?;
        self.touch(session)?;
        render_jbox_session_chrome(&session.id, mount)?;
        let config = self.paths.write_ssh_config(session)?;
        let command = format!("cd {mount} && exec bash -l");
        let status = Command::new("ssh")
            .args(["-F", config.to_str().unwrap(), "jbox", "-t", &command])
            .status()?;
        if !status.success() {
            bail!("ssh exited with {status}");
        }
        Ok(())
    }

    pub fn import_credentials(&self, all: bool, confirmed: bool, replace: bool) -> Result<()> {
        if !all {
            bail!(
                "credential import requires `--all`; jbox never guesses which provider credentials to copy"
            );
        }
        let candidates = self.paths.local_credentials()?;
        if candidates.is_empty() {
            println!("No supported local Jcode credential stores were found.");
            return Ok(());
        }
        println!("The following provider credential stores may be copied into jbox-managed state:");
        for credential in &candidates {
            println!(
                "- {} ({})",
                credential.provider_hint,
                credential.source.display()
            );
        }
        if !confirmed {
            println!(
                "Nothing was copied. Re-run with `jbox credentials import --all --yes` to explicitly copy these credentials. This never mounts your host credential directories."
            );
            return Ok(());
        }
        let report = self.paths.import_local_credentials(replace)?;
        for credential in &report.imported {
            println!("imported {}", credential.provider_hint);
        }
        for credential in &report.retained {
            println!(
                "retained existing jbox credential for {}; use --replace to overwrite it",
                credential.provider_hint
            );
        }
        println!(
            "Credentials are stored only under {} and are available to newly created jbox guests.",
            self.paths.credentials.join("jcode").display()
        );
        Ok(())
    }

    /// Copy the token for one explicitly named GitHub CLI account into isolated
    /// Jbox state. This never mounts or modifies the host GH configuration.
    pub fn import_github_cli_profile(
        &self,
        account: &str,
        confirmed: bool,
        replace: bool,
    ) -> Result<()> {
        if !confirmed {
            println!(
                "Nothing was copied. Re-run with `jbox credentials github import {account} --yes` to import only that GitHub CLI account into Jbox-managed state."
            );
            return Ok(());
        }
        let report = self.paths.import_github_cli_profile(account, replace)?;
        println!(
            "Imported GitHub CLI profile `{}` into {}. The token was not displayed.",
            report.account,
            report.destination.display()
        );
        Ok(())
    }

    /// Report whether an isolated account profile is suitable for a guest
    /// mount. This is metadata-only and never contacts GitHub.
    pub fn github_cli_profile_status(&self, account: &str) -> Result<()> {
        let report = self.paths.diagnose_github_cli_profile(account)?;
        println!(
            "GitHub CLI profile `{}` is ready at {} (token present: {}).",
            report.account,
            report.destination.display(),
            if report.token_present { "yes" } else { "no" }
        );
        Ok(())
    }

    /// Evaluate a future brokered GitHub action using only retained session
    /// state and local Git configuration. This deliberately performs no GitHub
    /// request, never reads a credential, and never changes a remote.
    pub fn plan_brokered_action(
        &self,
        id: &str,
        repository_name: &str,
        remote: &str,
        operation_name: &str,
        reference: Option<&str>,
    ) -> Result<()> {
        let operation = GitRepositoryOperation::parse_name(operation_name)?;
        let mut session = self.load_session(id)?;
        let repo = session
            .repos
            .iter()
            .find(|repo| repo.name == repository_name)
            .cloned()
            .with_context(|| format!("session {id} has no repository named `{repository_name}`"))?;
        let remote_url = self.git.remote_url(&repo.source, remote).ok();
        let repository = remote_url
            .as_deref()
            .and_then(github_repository_from_remote_url)
            .unwrap_or_default();
        let (grant_id, allowed, reason) = match session.git_access_policy.as_ref() {
            None => (
                None,
                false,
                "session has no frozen repository-scoped Git access policy".into(),
            ),
            Some(policy) => match remote_url.as_deref() {
                None => (
                    None,
                    false,
                    format!(
                        "could not inspect local remote `{remote}` for repository `{}`",
                        repo.name
                    ),
                ),
                Some(_) if repository.is_empty() => (
                    None,
                    false,
                    "remote is not an exact github.com OWNER/REPO URL".into(),
                ),
                Some(_) => match policy.repository_grants.iter().find(|grant| {
                    grant.repository == repository
                        && grant.remote.as_deref() == Some(remote)
                        && grant.delivery == GitCredentialDelivery::Brokered
                }) {
                    None => (
                        None,
                        false,
                        format!(
                            "no brokered grant authorizes remote `{remote}` for GitHub repository `{repository}`"
                        ),
                    ),
                    Some(grant) if !grant.allowed_operations.contains(&operation) => (
                        Some(grant.id.clone()),
                        false,
                        format!(
                            "brokered grant `{}` does not allow operation `{}`",
                            grant.id,
                            operation.as_str()
                        ),
                    ),
                    Some(grant) => {
                        match validate_brokered_plan_reference(grant, operation, reference) {
                            Ok(()) => (
                                Some(grant.id.clone()),
                                true,
                                format!(
                                    "brokered grant `{}` permits this dry-run plan; no network action was performed",
                                    grant.id
                                ),
                            ),
                            Err(reason) => (Some(grant.id.clone()), false, reason),
                        }
                    }
                },
            },
        };
        let plan = BrokeredActionPlan {
            id: uuid::Uuid::new_v4().simple().to_string(),
            created_at: Utc::now(),
            repository_name: repo.name,
            repository,
            remote: remote.to_owned(),
            remote_url,
            operation: operation.as_str().into(),
            reference: reference.map(str::to_owned),
            grant_id,
            allowed,
            reason,
        };
        session.brokered_plans.push(plan.clone());
        self.state.save(&session)?;
        println!(
            "Brokered plan {}: {} ({})",
            plan.id,
            if plan.allowed { "allowed" } else { "denied" },
            plan.reason
        );
        println!("No credential was read and no network action was performed.");
        Ok(())
    }

    /// Print the durable journal of non-mutating brokered action evaluations.
    pub fn list_brokered_plans(&self, id: &str) -> Result<()> {
        let session = self.load_session(id)?;
        if session.brokered_plans.is_empty() {
            println!("No brokered action plans for session {id}.");
            return Ok(());
        }
        for plan in &session.brokered_plans {
            println!(
                "{} {} {} {} {} {}",
                plan.created_at.to_rfc3339(),
                if plan.allowed { "allowed" } else { "denied" },
                plan.repository_name,
                plan.operation,
                plan.remote,
                plan.reference.as_deref().unwrap_or("-")
            );
            println!(
                "  plan={} grant={} reason={}",
                plan.id,
                plan.grant_id.as_deref().unwrap_or("-"),
                plan.reason
            );
        }
        Ok(())
    }

    pub fn stop(&self, id: &str) -> Result<()> {
        let mut session = self.load_session(id)?;
        self.stop_running_session(&mut session)?;
        println!("jbox session {id} stopped. Worktrees were retained.");
        Ok(())
    }

    /// Stop the guest and return only after every guest-visible Git metadata
    /// directory has been restored to its retained worktree. Lifecycle callers
    /// decide whether this is a final stop or a short maintenance interruption.
    fn stop_running_session(&self, session: &mut Session) -> Result<()> {
        if session.state != SessionState::Running {
            return Ok(());
        }
        self.engine.stop(&session.container_name)?;
        self.paths.stop_session_ssh_agent(session.ssh_agent_pid);
        self.paths.untrust_session_host(&session.known_hosts_tag)?;
        for repo in &session.repos {
            self.git.restore_and_import_guest_metadata(repo)?;
        }
        session.state = SessionState::Stopped;
        self.state.save(session)
    }

    /// Stop the selected machine. Stopping is session-wide, so confirmation
    /// explicitly calls out that sibling repositories will also disconnect.
    pub fn stop_from_repository(&self, input: &Path) -> Result<()> {
        let Some((session, _)) = self.select_repository_worktree(input, "stop", None)? else {
            return Ok(());
        };
        print!(
            "Stop session {} and disconnect all {} repository workspaces? [y/N]: ",
            session.id,
            session.repos.len()
        );
        io::stdout().flush()?;
        let mut confirmed = String::new();
        io::stdin().read_line(&mut confirmed)?;
        if !matches!(confirmed.trim(), "y" | "Y" | "yes" | "YES") {
            println!("stop cancelled.");
            return Ok(());
        }
        self.stop(&session.id)
    }

    /// Overlay one participating guest worktree's uncommitted changes on the
    /// matching original checkout for native testing. The patch remains
    /// private to the retained session until `overlay --undo` reverses it.
    pub fn overlay(&self, id: &str, input: &Path, undo: bool) -> Result<()> {
        let session = self.load_session(id)?;
        let source = Config::repository_root(input)?;
        let repo = session
            .repos
            .iter()
            .find(|repo| repo.source == source)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "session {id} has no worktree for {}; run `jbox overlay` from a participating host repository",
                    source.display()
                )
            })?;
        let patch = self
            .paths
            .sessions
            .join(id)
            .join("runtime/host-overlays")
            .join(format!("{}.patch", repo.name));

        let host_head = self.git.head(&repo.source)?;
        if host_head != repo.base_commit {
            bail!(
                "cannot {} overlay for {}: host {} is at {}, but session {} started at {}. Check out the original base before overlaying or undoing so Jbox cannot apply a patch to different history",
                if undo { "undo" } else { "apply" },
                repo.name,
                repo.source.display(),
                host_head,
                id,
                repo.base_commit
            );
        }
        if undo {
            if !patch.is_file() {
                bail!(
                    "session {id} has no active host overlay for {}; run `jbox overlay {id}` first",
                    repo.name
                );
            }
            self.git.apply_patch(&repo.source, &patch, true).with_context(|| {
                format!(
                    "cannot safely undo host overlay for {}. Host files touched by the overlay changed after it was applied; keep the patch at {} and inspect `git diff` before retrying",
                    repo.name,
                    patch.display()
                )
            })?;
            std::fs::remove_file(&patch)?;
            println!(
                "removed session {} overlay from host repository {}",
                id,
                repo.source.display()
            );
            return Ok(());
        }

        if patch.exists() {
            bail!(
                "session {id} already has an active host overlay for {}; run `jbox overlay {id} --undo` before applying it again",
                repo.name
            );
        }
        if !self.git.host_is_clean(repo)? {
            bail!(
                "cannot apply session {} overlay: host repository {} has uncommitted changes. Commit, stash, or restore them first so `jbox overlay {} --undo` has an unambiguous recovery path",
                id,
                repo.source.display(),
                id
            );
        }
        if !self.git.snapshot_session_changes(repo, &patch)? {
            bail!(
                "session {id} has no uncommitted changes in {}; use `jbox accept --checkpoint` for committed guest history",
                repo.name
            );
        }
        if let Err(error) = self.git.apply_patch(&repo.source, &patch, false) {
            let _ = std::fs::remove_file(&patch);
            return Err(error).with_context(|| {
                format!(
                    "could not apply session {id} overlay to host repository {}",
                    repo.source.display()
                )
            });
        }
        println!(
            "applied uncommitted changes from session {} to host {}. Run native tests now, then `jbox overlay {} --undo` to remove only this overlay.",
            id,
            repo.source.display(),
            id
        );
        Ok(())
    }

    /// Select a retained session for the current repository before applying or
    /// removing its overlay. This is the copy-pasteable repository-scoped UX.
    pub fn overlay_from_repository(&self, input: &Path, undo: bool) -> Result<()> {
        let action = if undo {
            "undo an overlay from"
        } else {
            "overlay"
        };
        let Some((session, _)) = self.select_repository_worktree(input, action, None)? else {
            return Ok(());
        };
        self.overlay(&session.id, input, undo)
    }

    /// Open a disposable host-native preview of a stopped session worktree.
    /// A preview is isolated from the primary checkout. Re-running this command
    /// replaces an existing preview after confirmation, which makes a fresh
    /// preview the natural discard operation.
    pub fn preview(&self, id: &str, input: &Path) -> Result<()> {
        let mut session = self.load_session(id)?;
        let source = Config::repository_root(input)?;
        let repo = session
            .repos
            .iter()
            .find(|repo| repo.source == source)
            .cloned()
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "session {id} has no worktree for {}; run `jbox preview` from a participating host repository",
                    source.display()
                )
            })?;
        self.preview_repository(&mut session, &repo)
    }

    pub fn preview_from_repository(&self, input: &Path) -> Result<()> {
        let Some((mut session, repo)) = self.select_repository_worktree(input, "preview", None)?
        else {
            return Ok(());
        };
        self.preview_repository(&mut session, &repo)
    }

    fn preview_repository(&self, session: &mut Session, repo: &RepoState) -> Result<()> {
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            bail!("`jbox preview` needs an interactive terminal");
        }
        if session.state == SessionState::Running {
            println!(
                "stopping session {} before opening its host-native preview; the retained guest worktree will be preserved.",
                session.id
            );
            self.stop_running_session(session)?;
        }

        let preview = self.preview_worktree_path(&session.id, repo);
        let seed = self.preview_seed_path(&session.id, repo);
        let branch = self.preview_branch(&session.id, repo);
        if preview.exists() {
            let changed = self.git.preview_has_changes(&preview, &repo.branch)?;
            if changed {
                if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
                    bail!(
                        "preview {} has changes; run `jbox preview` from an interactive terminal to confirm replacing it",
                        preview.display()
                    );
                }
                print!(
                    "Discard changed preview for session {} and create a fresh one? [y/N]: ",
                    session.id
                );
                io::stdout().flush()?;
                let mut confirmed = String::new();
                io::stdin().read_line(&mut confirmed)?;
                if !matches!(confirmed.trim(), "y" | "Y" | "yes" | "YES") {
                    println!("preview refresh cancelled.");
                    return Ok(());
                }
            }
            self.discard_preview(repo, &preview, &seed, &branch)?;
        }

        fs::create_dir_all(
            preview
                .parent()
                .context("preview worktree has no parent directory")?,
        )?;
        fs::set_permissions(
            preview
                .parent()
                .context("preview worktree has no parent directory")?,
            fs::Permissions::from_mode(0o700),
        )?;
        let seeded = self.git.snapshot_session_changes(repo, &seed)?;
        let author = self.preview_author(session)?;
        if let Err(error) = self
            .git
            .add_preview_worktree(repo, &preview, &branch, &author)
        {
            let _ = fs::remove_file(&seed);
            return Err(error);
        }
        if seeded && let Err(error) = self.git.apply_patch(&preview, &seed, false) {
            let _ = self.discard_preview(repo, &preview, &seed, &branch);
            return Err(error).context("could not apply session changes to preview");
        }

        println!(
            "Preview for session {} is isolated at {}. Run native tests or edit there, then exit and run `jbox accept` to keep it or `jbox preview` to discard it and start fresh.",
            session.id,
            preview.display()
        );
        let status = Command::new("bash")
            .args(["--noprofile", "--norc"])
            .current_dir(&preview)
            .env("JBOX_PREVIEW_SESSION", &session.id)
            .env("JBOX_PREVIEW_WORKTREE", &preview)
            .status()
            .context("could not open a local shell in preview worktree")?;
        if !status.success() {
            bail!("preview shell exited with {status}");
        }

        // A host-native preview requires the guest to be stopped while its Git
        // metadata is host-readable. Do not strand an attached Jcode client
        // after a test-only preview, though: a pristine preview can be removed
        // safely, after which the recorded conversation can be resumed.
        if self.git.preview_has_changes(&preview, &repo.branch)? {
            println!(
                "Preview {} has changes and remains available. The Jbox guest stays stopped so those changes can be reviewed before they become part of its worktree. Run `jbox accept` from the original host repository to adopt them, then `jbox resume` to return to Jcode.",
                preview.display()
            );
            return Ok(());
        }

        self.discard_preview(repo, &preview, &seed, &branch)?;
        println!(
            "Preview closed without source changes. Restarting session {} and reopening its recorded Jcode conversation.",
            session.id
        );
        self.resume(&session.id).with_context(|| {
            format!(
                "preview closed cleanly, but Jbox could not restart {}; run `jbox resume {}` from the original host repository",
                session.id, session.id
            )
        })?;
        let mut resumed = self.load_session(&session.id)?;
        self.attach_session(&mut resumed, &repo.mount).with_context(|| {
            format!(
                "session {} restarted, but Jcode could not reconnect; run `jbox attach {}` from the original host repository",
                session.id, session.id
            )
        })?;
        Ok(())
    }

    fn preview_author(&self, session: &Session) -> Result<ResolvedGitAuthor> {
        let (config, _) = Config::load(&session.config_path)?;
        config.git.author.resolve()
    }

    fn discard_preview(
        &self,
        repo: &RepoState,
        preview: &Path,
        seed: &Path,
        branch: &str,
    ) -> Result<()> {
        self.git.remove_preview_worktree(repo, preview, branch)?;
        let _ = fs::remove_file(seed);
        println!("discarded host-native preview for {}", repo.name);
        Ok(())
    }

    /// Adopt an active preview into the retained session branch. The preview
    /// begins as an exact copy of the guest's dirty state, so the original
    /// seed must still match before its host edits can replace that state.
    fn adopt_preview(&self, session: &mut Session, repo: &RepoState) -> Result<bool> {
        let preview = self.preview_worktree_path(&session.id, repo);
        if !preview.is_dir() {
            return Ok(false);
        }
        if session.state != SessionState::Stopped {
            bail!(
                "cannot accept preview for running session {}; stop or recreate the preview first",
                session.id
            );
        }
        let seed = self.preview_seed_path(&session.id, repo);
        let current = seed.with_extension("current.patch");
        let current_seeded = self.git.snapshot_session_changes(repo, &current)?;
        let seeded = seed.is_file();
        let unchanged =
            seeded == current_seeded && (!seeded || fs::read(&seed)? == fs::read(&current)?);
        let _ = fs::remove_file(&current);
        if !unchanged {
            bail!(
                "retained session worktree {} changed after preview creation. Its preview remains at {}; inspect or discard it with `jbox preview` before accepting",
                repo.name,
                preview.display()
            );
        }

        self.git.checkpoint_preview_changes(&preview, &session.id)?;
        let branch = self.preview_branch(&session.id, repo);
        self.git.adopt_preview_commit(repo, &branch)?;
        self.discard_preview(repo, &preview, &seed, &branch)?;
        self.touch(session)?;
        println!(
            "adopted preview edits into session {} for {}",
            session.id, repo.name
        );
        Ok(true)
    }

    /// Accept the latest committed snapshot from every repository in a session
    /// into the explicitly selected host branch. Unlike `stop`, this keeps a
    /// running guest and its isolated Git metadata intact for further work.
    pub fn accept(&self, id: &str, target: &str, options: AcceptOptions) -> Result<()> {
        let mut session = self.load_session(id)?;
        if session
            .repos
            .iter()
            .any(|repo| self.preview_worktree_path(&session.id, repo).is_dir())
        {
            bail!(
                "session {id} has an active preview; run `jbox accept` from the participating host repository so Jbox can adopt that preview into the checked-out branch"
            );
        }
        let targets = vec![target.to_owned(); session.repos.len()];
        let repos = session.repos.clone();
        self.accept_snapshots(&mut session, &repos, &targets, options)
    }

    /// Interactively select a session from the current repository, then
    /// accept every repository in that development machine. With no explicit
    /// branch each host repository uses its own checked-out branch, which
    /// supports sessions spanning repositories with different default names.
    pub fn accept_all_from_repository(
        &self,
        input: &Path,
        target: Option<&str>,
        options: AcceptOptions,
    ) -> Result<()> {
        let Some((mut session, _)) =
            self.select_repository_worktree(input, "accept all worktrees from", None)?
        else {
            return Ok(());
        };
        if session
            .repos
            .iter()
            .any(|repo| self.preview_worktree_path(&session.id, repo).is_dir())
        {
            bail!(
                "session {} has an active preview; run repository-scoped `jbox accept` from that preview's original host repository so Jbox can adopt it first",
                session.id
            );
        }
        let targets = session
            .repos
            .iter()
            .map(|repo| match target {
                Some(target) => Ok(target.to_owned()),
                None => {
                    let branch = self.git.current_branch(&repo.source)?;
                    if branch.is_empty() {
                        bail!(
                            "cannot accept all: host repository {} is detached; check out a branch or pass --into <branch>",
                            repo.source.display()
                        );
                    }
                    Ok(branch)
                }
            })
            .collect::<Result<Vec<_>>>()?;

        println!(
            "Accept every repository from session {} into these host branches:",
            session.id
        );
        for (repo, target) in session.repos.iter().zip(&targets) {
            println!("  {}: {} -> {target}", repo.name, repo.branch);
        }
        let action = if options.merge {
            "Merge"
        } else {
            "Fast-forward"
        };
        print!(
            "{action} all {} worktrees from session {}? [y/N]: ",
            session.repos.len(),
            session.id
        );
        io::stdout().flush()?;
        let mut confirmed = String::new();
        io::stdin().read_line(&mut confirmed)?;
        if !matches!(confirmed.trim(), "y" | "Y" | "yes" | "YES") {
            println!("accept all cancelled.");
            return Ok(());
        }
        let repos = session.repos.clone();
        self.accept_snapshots(&mut session, &repos, &targets, options)
    }

    /// Interactively accept exactly the repository selected by the current
    /// directory. This avoids surprising cross-repository acceptance when a
    /// multi-repository session is selected from one checkout.
    pub fn accept_from_repository(
        &self,
        input: &Path,
        target: Option<&str>,
        options: AcceptOptions,
    ) -> Result<()> {
        let repository = Config::repository_root(input)?;
        let target = match target {
            Some(target) => target.to_owned(),
            None => self.git.current_branch(&repository)?,
        };
        if target.is_empty() {
            bail!(
                "{} is detached; check out the branch to accept into or pass --into <branch>",
                repository.display()
            );
        }
        let action = if options.merge {
            "merge"
        } else {
            "fast-forward"
        };
        let selection_action = format!("{action} `{target}` from");
        let Some((mut session, repo)) =
            self.select_repository_worktree(input, &selection_action, None)?
        else {
            return Ok(());
        };
        let has_preview = self.preview_worktree_path(&session.id, &repo).is_dir();
        let Some(options) = self.prompt_merge_if_diverged(&session, &repo, &target, options)?
        else {
            return Ok(());
        };
        let action = if options.merge {
            "Merge"
        } else {
            "Fast-forward"
        };
        print!(
            "{action} `{target}` to {} from session {}? [y/N]: ",
            repo.branch, session.id
        );
        io::stdout().flush()?;
        let mut confirmed = String::new();
        io::stdin().read_line(&mut confirmed)?;
        if !matches!(confirmed.trim(), "y" | "Y" | "yes" | "YES") {
            println!("accept cancelled.");
            return Ok(());
        }
        if has_preview {
            self.adopt_preview(&mut session, &repo)?;
        }
        self.accept_snapshots(
            &mut session,
            std::slice::from_ref(&repo),
            &[target],
            options,
        )
    }

    /// Repository-scoped acceptance is interactive already. If its clean host
    /// branch cannot fast-forward, offer the explicit merge right there rather
    /// than making the user repeat the selection with `--merge`.
    fn prompt_merge_if_diverged(
        &self,
        session: &Session,
        repo: &RepoState,
        target: &str,
        mut options: AcceptOptions,
    ) -> Result<Option<AcceptOptions>> {
        if options.merge {
            return Ok(Some(options));
        }
        // Import first so the ancestry question covers every guest commit
        // created since the prior accept, while leaving the host branch alone.
        self.git.import_guest_commits(repo)?;
        self.git.preflight_accept_target(repo, target)?;
        if (!options.stash_host && !self.git.host_is_clean(repo)?)
            || self.git.snapshot_can_fast_forward(repo, target)?
        {
            return Ok(Some(options));
        }
        println!(
            "Fast-forward cannot accept `{target}` because it has diverged from session branch `{}`.",
            repo.branch
        );
        println!(
            "A merge creates a host merge commit. If Git reports conflicts, the jbox session remains available and `jbox accept --continue` or `jbox accept --abort` completes recovery."
        );
        print!(
            "Create a merge from {} for session {} now? [y/N]: ",
            repo.branch, session.id
        );
        io::stdout().flush()?;
        let mut confirmed = String::new();
        io::stdin().read_line(&mut confirmed)?;
        if !matches!(confirmed.trim(), "y" | "Y" | "yes" | "YES") {
            println!("accept cancelled. No host branch was changed.");
            return Ok(None);
        }
        options.merge = true;
        Ok(Some(options))
    }

    /// Complete a host merge created by an earlier `jbox accept --merge`.
    /// The selected jbox session is retained throughout. Git itself remains
    /// responsible for the user's conflict resolution content.
    pub fn continue_accept_from_repository(&self, input: &Path) -> Result<()> {
        let Some((mut session, repo)) =
            self.select_paused_acceptance_worktree(input, "continue")?
        else {
            return Ok(());
        };
        let Some(conflicts) = self.git.host_merge_conflicts(&repo)? else {
            bail!(
                "no acceptance merge is paused in {}; choose the worktree whose host checkout is merging",
                repo.source.display()
            );
        };
        if !conflicts.is_empty() {
            println!(
                "Acceptance is paused for session {}. Host merge conflicts in {}:\n{}",
                session.id,
                repo.source.display(),
                conflicts
            );
            bail!(
                "resolve and stage those files, then rerun `jbox accept --continue`; use `jbox accept --abort` to abandon the host merge"
            );
        }
        print!(
            "Commit the staged host merge for session {} and keep its jbox worktree? [y/N]: ",
            session.id
        );
        io::stdout().flush()?;
        let mut confirmed = String::new();
        io::stdin().read_line(&mut confirmed)?;
        if !matches!(confirmed.trim(), "y" | "Y" | "yes" | "YES") {
            println!("continue acceptance cancelled. The host merge remains paused.");
            return Ok(());
        }
        self.git.continue_host_merge(&repo)?;
        println!(
            "completed acceptance merge for {}. Jbox session {} remains retained.",
            repo.name, session.id
        );
        self.touch(&mut session)
    }

    /// Abort only the pending host-side merge created by `accept --merge`.
    /// The generated worktree and its session branch remain available for a
    /// later rebase, merge, or inspection.
    pub fn abort_accept_from_repository(&self, input: &Path) -> Result<()> {
        let Some((mut session, repo)) = self.select_paused_acceptance_worktree(input, "abort")?
        else {
            return Ok(());
        };
        let Some(conflicts) = self.git.host_merge_conflicts(&repo)? else {
            bail!(
                "no acceptance merge is paused in {}; choose the worktree whose host checkout is merging",
                repo.source.display()
            );
        };
        println!(
            "Abort the host merge for session {} in {}. The jbox session branch {} stays retained.{}",
            session.id,
            repo.source.display(),
            repo.branch,
            if conflicts.is_empty() {
                ""
            } else {
                " Unresolved files are present."
            }
        );
        print!("Abort this host merge? [y/N]: ");
        io::stdout().flush()?;
        let mut confirmed = String::new();
        io::stdin().read_line(&mut confirmed)?;
        if !matches!(confirmed.trim(), "y" | "Y" | "yes" | "YES") {
            println!("abort acceptance cancelled. The host merge remains paused.");
            return Ok(());
        }
        self.git.abort_host_merge(&repo)?;
        println!(
            "aborted host merge for {}. Jbox session {} and branch {} remain retained.",
            repo.name, session.id, repo.branch
        );
        self.touch(&mut session)
    }

    fn accept_snapshots(
        &self,
        session: &mut Session,
        repos: &[RepoState],
        targets: &[String],
        options: AcceptOptions,
    ) -> Result<()> {
        if repos.len() != targets.len() {
            bail!("internal error: every accepted repository needs an acceptance target");
        }

        // Detect every unresolved conflict before making a checkpoint commit in
        // any sibling worktree. This prevents a multi-repository command from
        // producing a partial set of surprise commits.
        if options.checkpoint {
            for repo in repos {
                self.git.validate_session_checkpoint(repo)?;
            }
            for repo in repos {
                if self.git.checkpoint_session_changes(repo, &session.id)? {
                    println!("checkpointed generated worktree changes for {}", repo.name);
                }
            }
        }
        // Import every guest branch, and preflight every host checkout, before
        // moving any host ref. A divergent sibling therefore leaves every host
        // repository untouched.
        for repo in repos {
            self.git.import_guest_commits(repo)?;
        }

        // Validate checked-out target branches before temporarily moving host
        // files into a stash. The actual clean-check runs after the stash.
        if options.stash_host {
            for (repo, target) in repos.iter().zip(targets) {
                self.git.preflight_accept_target(repo, target)?;
            }
        }

        let mut stashes = Vec::new();
        if options.stash_host {
            for repo in repos {
                if let Some(stash) = self.git.stash_host_changes(repo, &session.id)? {
                    println!(
                        "preserved uncommitted host changes for {} in a temporary stash",
                        repo.name
                    );
                    stashes.push((repo, stash));
                }
            }
        }

        let accept_result = (|| -> Result<()> {
            for (repo, target) in repos.iter().zip(targets) {
                if options.merge {
                    self.git.preflight_merge_snapshot(repo, target)?;
                } else {
                    self.git.preflight_accept_snapshot(repo, target)?;
                }
            }
            for (repo, target) in repos.iter().zip(targets) {
                if options.merge {
                    self.git.merge_snapshot(repo, target)?;
                } else {
                    self.git.fast_forward_snapshot(repo, target)?;
                }
                let verb = if options.merge { "merged" } else { "accepted" };
                println!(
                    "{verb} {} snapshot from {} into {}",
                    repo.name, repo.branch, target
                );
            }
            Ok(())
        })();

        if let Err(error) = accept_result {
            if !stashes.is_empty() {
                eprintln!(
                    "host changes remain safely stashed because acceptance did not finish; inspect `git stash list` in each affected host repository before retrying"
                );
            }
            return Err(error);
        }

        for (repo, stash) in stashes {
            self.git.restore_host_stash(repo, &stash)?;
            println!("restored preserved host changes for {}", repo.name);
        }

        self.touch(session)?;
        if session.state == SessionState::Running {
            println!(
                "jbox session {} remains running for further work.",
                session.id
            );
        }
        Ok(())
    }

    /// Rebase every worktree in the selected development machine. A live guest
    /// is stopped only after every participating repository has passed a
    /// non-mutating preflight, so an avoidable sibling failure cannot disconnect
    /// the entire machine. Once all rebases succeed, a guest stopped by this
    /// command is restarted automatically so already-attached Jcode clients do
    /// not remain in a reconnect loop.
    pub fn rebase_from_repository(&self, input: &Path, onto: Option<&str>) -> Result<()> {
        let Some((mut session, _)) = self.select_repository_worktree(input, "rebase", None)? else {
            return Ok(());
        };

        let targets = session
            .repos
            .iter()
            .map(|repo| match onto {
                Some(branch) => Ok(branch.to_owned()),
                None => {
                    let branch = self.git.current_branch(&repo.source)?;
                    if branch.is_empty() {
                        bail!(
                            "cannot rebase session {}: host repository {} is detached; check out a branch there or pass --onto <branch>",
                            session.id,
                            repo.source.display()
                        );
                    }
                    Ok(branch)
                }
            })
            .collect::<Result<Vec<_>>>()?;

        // This must precede guest shutdown. It checks every retained worktree
        // and every requested host target without creating a checkpoint, staging
        // nested repository state, or modifying any branch.
        for (repo, target) in session.repos.iter().zip(&targets) {
            self.git.preflight_rebase_worktree(repo, target)?;
        }

        println!("Rebase every repository in session {}:", session.id);
        for (repo, target) in session.repos.iter().zip(&targets) {
            println!("  {}: {} -> {target}", repo.name, repo.branch);
        }
        if session.state == SessionState::Running {
            println!(
                "The shared guest will go offline briefly while Git metadata is synchronized. Attached Jcode clients may show reconnecting, then reconnect automatically after jbox restarts the guest."
            );
        }
        print!(
            "Rebase all {} worktrees in session {}? [y/N]: ",
            session.repos.len(),
            session.id
        );
        io::stdout().flush()?;
        let mut confirmed = String::new();
        io::stdin().read_line(&mut confirmed)?;
        if !matches!(confirmed.trim(), "y" | "Y" | "yes" | "YES") {
            println!("rebase cancelled.");
            return Ok(());
        }
        let restart_guest = session.state == SessionState::Running;
        if restart_guest {
            println!(
                "temporarily stopping {} to safely synchronize its Git metadata...",
                session.id
            );
            self.stop_running_session(&mut session)?;
        }
        for (repo, target) in session.repos.iter().zip(&targets) {
            self.git.rebase_worktree(repo, target).with_context(|| {
                format!(
                    "session {} remains stopped because rebase needs attention in {}. Rebase progress before it is retained; resolve this worktree with `jbox resolve {}` or locally, then rerun `jbox rebase`. When all worktrees are resolved, run `jbox resume {}` to restore attached Jcode clients",
                    session.id, repo.name, session.id, session.id
                )
            })?;
            println!("rebased {} onto `{target}`", repo.name);
        }
        if restart_guest {
            println!(
                "All worktrees rebased. Restarting {} so attached Jcode clients can reconnect...",
                session.id
            );
            self.resume(&session.id).with_context(|| {
                format!(
                    "rebases completed, but jbox could not restart {}. Run `jbox resume {}` after resolving the reported startup problem",
                    session.id, session.id
                )
            })?;
            println!(
                "{} is running again. Existing Jcode clients should reconnect to their saved conversation shortly.",
                session.id
            );
        }
        println!(
            "rebased all {} worktrees in session {}. Inspect and accept each snapshot when ready.",
            session.repos.len(),
            session.id
        );
        Ok(())
    }

    /// Synchronize every host repository in the selected development machine.
    /// Each host uses its own explicitly configured upstream. A journal in the
    /// session state makes a later conflict or failed push recoverable without
    /// losing accepted work or guessing which repositories already finished.
    pub fn sync_from_repository(&self, input: &Path, options: SyncOptions) -> Result<()> {
        let Some((mut session, _)) = self.select_repository_worktree(input, "synchronize", None)?
        else {
            return Ok(());
        };

        if options.abort {
            return self.abort_sync(&mut session);
        }
        if session.sync.is_some() && !options.continue_sync {
            bail!(
                "session {} has a retained synchronization plan; resolve any reported Git operation, then run `jbox sync --continue`, or run `jbox sync --abort` to abandon only its paused rebase",
                session.id
            );
        }
        if options.continue_sync && session.sync.is_none() {
            bail!(
                "session {} has no retained synchronization plan; run `jbox sync` instead",
                session.id
            );
        }

        let checkpoint = session
            .sync
            .as_ref()
            .map_or(options.checkpoint, |progress| progress.checkpoint);
        let (mut progress, problems) =
            self.sync_plan(&session, checkpoint, options.continue_sync)?;
        self.print_sync_plan(&session, &progress, checkpoint, &problems);
        if !problems.is_empty() {
            bail!(
                "jbox sync made no branch or remote changes because {} repository issue(s) need attention",
                problems.len()
            );
        }
        if options.dry_run {
            println!("dry run complete. No branches, worktrees, or remotes were changed.");
            return Ok(());
        }
        if !options.yes
            && !confirm(&format!(
                "Synchronize all {} repositories in session {}?",
                session.repos.len(),
                session.id
            ))?
        {
            println!("sync cancelled. No branches or remotes were changed.");
            return Ok(());
        }

        let restart_guest = session.state == SessionState::Running
            || session
                .sync
                .as_ref()
                .is_some_and(|existing| existing.restart_guest);
        progress.restart_guest = restart_guest;
        session.sync = Some(progress);
        self.state.save(&session)?;
        if restart_guest {
            println!(
                "Stopping {} while its host branches and worktrees are synchronized...",
                session.id
            );
            self.stop_running_session(&mut session)?;
        }

        if checkpoint {
            self.checkpoint_sync_worktrees(&mut session)?;
        }
        self.sync_host_branches(&mut session)?;
        self.sync_guest_worktrees(&mut session)?;
        self.sync_accept(&mut session)?;

        println!("All local repositories are synchronized and accepted.");
        println!(
            "Pushing can update independent remotes and is not atomic across repositories. If one push fails, completed pushes remain published and unfinished repositories stay in the retained sync journal."
        );
        if !options.yes
            && !confirm(&format!(
                "Push all {} synchronized host branches?",
                session.repos.len()
            ))?
        {
            println!(
                "push cancelled. Local accepted commits are retained; run `jbox sync --continue` to push them later."
            );
            return Ok(());
        }
        self.sync_push(&mut session)?;

        let restart_guest = session
            .sync
            .as_ref()
            .is_some_and(|progress| progress.restart_guest);
        session.sync = None;
        self.state.save(&session)?;
        if restart_guest {
            println!("All repositories pushed. Restarting {}...", session.id);
            self.resume(&session.id)?;
        }
        println!(
            "synchronized and pushed all {} repositories in session {}.",
            session.repos.len(),
            session.id
        );
        Ok(())
    }

    fn sync_plan(
        &self,
        session: &Session,
        checkpoint: bool,
        continuing: bool,
    ) -> Result<(SyncProgress, Vec<String>)> {
        let previous = session.sync.as_ref();
        let mut repositories = Vec::new();
        let mut problems = Vec::new();
        for repo in &session.repos {
            if self.host_overlay_path(&session.id, repo).is_file() {
                problems.push(format!(
                    "{} has an active host overlay. Run `jbox overlay --undo` from {} first.",
                    repo.name,
                    repo.source.display()
                ));
                continue;
            }
            if self.preview_worktree_path(&session.id, repo).is_dir() {
                problems.push(format!(
                    "{} has an active host-native preview. Accept or discard it from {} before sync.",
                    repo.name,
                    repo.source.display()
                ));
                continue;
            }
            match self.git.in_progress_operation(&repo.worktree) {
                Ok(Some(operation)) => {
                    problems.push(format!(
                        "{} has a guest Git {operation} in progress in {}. Resolve or abort it before sync.",
                        repo.name,
                        repo.worktree.display()
                    ));
                    continue;
                }
                Ok(None) => {}
                Err(error) => {
                    problems.push(format!("{}: {error:#}", repo.name));
                    continue;
                }
            }
            match self.git.current_branch(&repo.worktree) {
                Ok(branch) if branch == repo.branch => {}
                Ok(branch) => {
                    problems.push(format!(
                        "{} worktree {} is on `{branch}`, expected session branch `{}`. Restore that branch before sync.",
                        repo.name,
                        repo.worktree.display(),
                        repo.branch
                    ));
                    continue;
                }
                Err(error) => {
                    problems.push(format!("{}: {error:#}", repo.name));
                    continue;
                }
            }
            let upstream = match self.git.upstream(&repo.source) {
                Ok(upstream) => upstream,
                Err(error) => {
                    problems.push(format!("{}: {error:#}", repo.name));
                    continue;
                }
            };
            if let Err(error) = self.git.preflight_upstream_fetch(&repo.source, &upstream) {
                problems.push(format!("{}: {error:#}", repo.name));
                continue;
            }
            let dirty = match self.git.validate_session_checkpoint(repo) {
                Ok(dirty) => dirty,
                Err(error) => {
                    problems.push(format!("{}: {error:#}", repo.name));
                    continue;
                }
            };
            if dirty && !checkpoint {
                problems.push(format!(
                    "{} has visible generated-worktree changes. Run `jbox sync --checkpoint` from {} to commit them only to its session branch.",
                    repo.name,
                    repo.source.display()
                ));
                continue;
            }
            let rebase_preflight = if dirty {
                self.git
                    .preflight_rebase_target(&repo.source, &upstream.branch)
            } else {
                self.git.preflight_rebase_worktree(repo, &upstream.branch)
            };
            if let Err(error) = rebase_preflight {
                problems.push(format!("{}: {error:#}", repo.name));
                continue;
            }
            let previous_repo = previous.and_then(|progress| {
                progress.repositories.iter().find(|candidate| {
                    candidate.name == repo.name
                        && candidate.host_branch == upstream.branch
                        && candidate.upstream_remote == upstream.remote
                        && candidate.upstream_ref == upstream.remote_ref
                })
            });
            if continuing && previous_repo.is_none() {
                problems.push(format!(
                    "{} no longer matches its retained sync target. Run `jbox sync --abort`, then start a new `jbox sync` after reviewing its branch and upstream.",
                    repo.name
                ));
                continue;
            }
            repositories.push(SyncRepositoryProgress {
                name: repo.name.clone(),
                host_branch: upstream.branch,
                upstream_remote: upstream.remote,
                upstream_ref: upstream.remote_ref,
                original_host_head: previous_repo.map_or_else(
                    || self.git.head(&repo.source),
                    |entry| Ok(entry.original_host_head.clone()),
                )?,
                original_guest_head: previous_repo.map_or_else(
                    || self.git.head(&repo.worktree),
                    |entry| Ok(entry.original_guest_head.clone()),
                )?,
                stage: previous_repo.map_or(SyncStage::Planned, |entry| entry.stage),
            });
        }
        Ok((
            SyncProgress {
                checkpoint,
                restart_guest: false,
                repositories,
            },
            problems,
        ))
    }

    fn print_sync_plan(
        &self,
        session: &Session,
        progress: &SyncProgress,
        checkpoint: bool,
        problems: &[String],
    ) {
        println!("Synchronization plan for session {}:", session.id);
        for repository in &progress.repositories {
            println!(
                "  {}: {} -> {}/{} [{}]",
                repository.name,
                repository.host_branch,
                repository.upstream_remote,
                repository.upstream_ref,
                format_sync_stage(repository.stage)
            );
        }
        if checkpoint {
            println!("  generated-worktree changes: checkpoint before rebase");
        }
        if !problems.is_empty() {
            println!("Synchronization needs attention:");
            for problem in problems {
                println!("  - {problem}");
            }
        }
    }

    fn sync_host_branches(&self, session: &mut Session) -> Result<()> {
        let targets = self.sync_targets(session)?;
        for (repo, target, stage) in targets {
            if stage >= SyncStage::HostSynchronized && stage != SyncStage::Accepted {
                continue;
            }
            self.git
                .rebase_host_onto_upstream(&repo.source, &target)
                .with_context(|| self.sync_recovery_message(session, &repo))?;
            if stage != SyncStage::Accepted {
                self.update_sync_stage(session, &repo.name, SyncStage::HostSynchronized)?;
            }
            println!(
                "synchronized host {} onto {}/{}",
                repo.name, target.remote, target.remote_ref
            );
            if stage == SyncStage::Accepted {
                self.git
                    .align_accepted_worktree(&repo, &target.branch)
                    .with_context(|| self.sync_recovery_message(session, &repo))?;
                println!(
                    "aligned accepted guest {} with `{}`",
                    repo.name, target.branch
                );
            }
        }
        Ok(())
    }

    fn sync_guest_worktrees(&self, session: &mut Session) -> Result<()> {
        let targets = self.sync_targets(session)?;
        for (repo, target, stage) in targets {
            if stage >= SyncStage::GuestRebased {
                continue;
            }
            self.git
                .rebase_worktree(&repo, &target.branch)
                .with_context(|| self.sync_recovery_message(session, &repo))?;
            self.update_sync_stage(session, &repo.name, SyncStage::GuestRebased)?;
            println!("rebased guest {} onto `{}`", repo.name, target.branch);
        }
        Ok(())
    }

    fn sync_accept(&self, session: &mut Session) -> Result<()> {
        let targets = self.sync_targets(session)?;
        for (repo, target, stage) in targets {
            if stage >= SyncStage::Accepted {
                continue;
            }
            self.git
                .accept_snapshot(&repo, &target.branch)
                .with_context(|| self.sync_recovery_message(session, &repo))?;
            self.update_sync_stage(session, &repo.name, SyncStage::Accepted)?;
            println!("accepted {} into `{}`", repo.name, target.branch);
        }
        Ok(())
    }

    fn sync_push(&self, session: &mut Session) -> Result<()> {
        let targets = self.sync_targets(session)?;
        for (repo, target, stage) in targets {
            if stage == SyncStage::Pushed {
                continue;
            }
            self.git
                .push_upstream(&repo.source, &target)
                .with_context(|| self.sync_recovery_message(session, &repo))?;
            self.update_sync_stage(session, &repo.name, SyncStage::Pushed)?;
            println!(
                "pushed {} to {}/{}",
                repo.name, target.remote, target.remote_ref
            );
        }
        Ok(())
    }

    fn checkpoint_sync_worktrees(&self, session: &mut Session) -> Result<()> {
        for repo in &session.repos {
            self.git.validate_session_checkpoint(repo)?;
        }
        for repo in &session.repos {
            if self.git.checkpoint_session_changes(repo, &session.id)? {
                println!("checkpointed generated worktree changes for {}", repo.name);
            }
        }
        Ok(())
    }

    fn sync_targets(&self, session: &Session) -> Result<Vec<(RepoState, Upstream, SyncStage)>> {
        let progress = session
            .sync
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("internal error: sync progress was not recorded"))?;
        session
            .repos
            .iter()
            .map(|repo| {
                let entry = progress
                    .repositories
                    .iter()
                    .find(|entry| entry.name == repo.name)
                    .ok_or_else(|| {
                        anyhow::anyhow!("internal error: no sync target for {}", repo.name)
                    })?;
                Ok((
                    repo.clone(),
                    Upstream {
                        branch: entry.host_branch.clone(),
                        remote: entry.upstream_remote.clone(),
                        remote_ref: entry.upstream_ref.clone(),
                    },
                    entry.stage,
                ))
            })
            .collect()
    }

    fn update_sync_stage(&self, session: &mut Session, name: &str, stage: SyncStage) -> Result<()> {
        let progress = session
            .sync
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("internal error: sync progress was not recorded"))?;
        let entry = progress
            .repositories
            .iter_mut()
            .find(|entry| entry.name == name)
            .ok_or_else(|| anyhow::anyhow!("internal error: no sync progress for {name}"))?;
        entry.stage = stage;
        self.state.save(session)
    }

    fn sync_recovery_message(&self, session: &Session, repo: &RepoState) -> String {
        format!(
            "synchronization is retained for session {}. Resolve Git in {}, then run `jbox sync --continue` from {}",
            session.id,
            repo.source.display(),
            repo.source.display()
        )
    }

    fn abort_sync(&self, session: &mut Session) -> Result<()> {
        if session.sync.is_none() {
            bail!(
                "session {} has no retained synchronization to abort",
                session.id
            );
        }
        let mut aborted = 0;
        for repo in &session.repos {
            for worktree in [&repo.source, &repo.worktree] {
                if self.git.in_progress_operation(worktree)? == Some("rebase") {
                    Command::new("git")
                        .arg("-C")
                        .arg(worktree)
                        .args(["rebase", "--abort"])
                        .status()
                        .with_context(|| {
                            format!("could not abort rebase in {}", worktree.display())
                        })?
                        .success()
                        .then_some(())
                        .ok_or_else(|| {
                            anyhow::anyhow!("could not abort rebase in {}", worktree.display())
                        })?;
                    aborted += 1;
                }
            }
        }
        session.sync = None;
        self.state.save(session)?;
        println!(
            "aborted {aborted} paused rebase operation(s). Completed host rebases, accepted commits, and pushes were retained."
        );
        Ok(())
    }

    /// Open a host-local shell in the matching retained worktree. This is an
    /// intentional escape hatch for resolving a paused rebase or merge before
    /// a guest can safely be resumed. It never starts a container or changes
    /// the worktree itself.
    pub fn resolve(&self, id: &str, input: &Path) -> Result<()> {
        let session = self.load_session(id)?;
        let repository = Config::repository_root(input)?;
        let repo = session
            .repos
            .iter()
            .find(|repo| repo.source == repository)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "session {id} has no worktree for {}; run `jbox resolve` from a participating repository",
                    repository.display()
                )
            })?;
        self.resolve_worktree(&session, repo)
    }

    pub fn resolve_from_repository(&self, input: &Path) -> Result<()> {
        let Some((session, repo)) = self.select_repository_worktree(input, "resolve", None)? else {
            return Ok(());
        };
        self.resolve_worktree(&session, &repo)
    }

    fn resolve_worktree(&self, session: &Session, repo: &RepoState) -> Result<()> {
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            bail!("`jbox resolve` needs an interactive terminal");
        }
        println!(
            "Opening a local host shell in retained worktree {} for session {}.",
            repo.worktree.display(),
            session.id
        );
        println!(
            "No guest is started and jbox changes no files. Resolve the Git operation, run `git rebase --continue` or `git merge --continue`, then exit and run `jbox resume`."
        );
        let status = Command::new("bash")
            .args(["--noprofile", "--norc"])
            .current_dir(&repo.worktree)
            .env("JBOX_RETAINED_SESSION", &session.id)
            .env("JBOX_RETAINED_WORKTREE", &repo.worktree)
            .status()
            .context("could not open a local shell in the retained worktree")?;
        if !status.success() {
            bail!("retained worktree shell exited with {status}");
        }
        Ok(())
    }

    /// Inspect one worktree belonging to the repository beneath the current
    /// directory. A status remains repository-scoped, while a diff enumerates
    /// the complete development machine so coordinated changes are visible
    /// before accepting or testing the project on the host.
    pub fn status_from_repository(&self, input: &Path, diff: bool) -> Result<()> {
        let action = if diff { "diff" } else { "inspect" };
        let Some((session, repo)) = self.select_repository_worktree(input, action, None)? else {
            return Ok(());
        };
        if diff {
            println!(
                "Jbox project session {} has {} repository worktree(s). Showing all diffs.",
                session.id,
                session.repos.len()
            );
            for repo in &session.repos {
                self.status_repository_worktree(&session, repo, true)?;
            }
            Ok(())
        } else {
            self.status_repository_worktree(&session, &repo, false)
        }
    }

    /// Restart a stopped session without attaching. Internal callers use this
    /// when they need to continue a larger workflow before opening Jcode.
    pub fn resume(&self, id: &str) -> Result<()> {
        self.restart_session_with_image_refresh(id, false)
    }

    /// Restart a stopped session and attach to Jcode, or attach directly when
    /// the retained session is already running. Select the invoking repository
    /// when this session contains multiple worktrees.
    pub fn resume_with_image_refresh(&self, id: &str, refresh_image: bool) -> Result<()> {
        self.restart_session_with_image_refresh(id, refresh_image)?;
        self.attach(id)
    }

    /// Reuse the worktree branch and image. A fresh SSH key and runtime state
    /// are created only for a stopped guest. Offer to checkpoint visible dirty
    /// worktrees before recreating isolated guest Git metadata.
    fn restart_session_with_image_refresh(&self, id: &str, refresh_image: bool) -> Result<()> {
        let mut session = self.load_session(id)?;
        if session.sync.is_some() {
            bail!(
                "cannot resume session {id} while synchronization is retained; resolve the reported Git operation and run `jbox sync --continue`, or run `jbox sync --abort` before resuming"
            );
        }
        if session.state == SessionState::Running {
            if refresh_image {
                bail!("cannot refresh the image of running session {id}; stop it first");
            }
            println!("jbox session {id} is already running.");
            return Ok(());
        }
        if session
            .repos
            .iter()
            .any(|repo| self.preview_worktree_path(&session.id, repo).is_dir())
        {
            bail!(
                "cannot resume session {id} while it has an active host-native preview. Run `jbox accept` to keep the preview or `jbox preview` to discard and replace it first"
            );
        }
        if self.engine.is_running(&session.container_name)? {
            bail!(
                "runtime container for {id} is unexpectedly still running; use `jbox attach {id}` or `jbox stop {id}` first"
            );
        }
        let (config, primary) = Config::load(&session.config_path)?;
        engine::validate_ssh_network(&config.network)?;
        self.validate_resume_config(&session, &config, &primary)?;
        // Images are normally pinned to the session. Opt in to rebuilding after
        // a guest startup fix, without replacing the pinned image on failure.
        let image = if refresh_image {
            ImageManager::new(&self.paths).ensure(&config, &primary)?
        } else {
            session.image.clone()
        };
        if !config.jcode.persistent_credentials {
            // The old guest home lived on a tmpfs, so its Jcode session IDs
            // cannot be resumed. Retain worktrees but start fresh conversations.
            for repo in &session.repos {
                self.paths
                    .forget_jcode_session_id(&session.id, &repo.mount)?;
            }
            self.paths.forget_legacy_jcode_session_id(&session.id)?;
        }
        self.engine.check()?;
        self.offer_priming_if_needed(config.network.internet)?;
        // A guest can be stopped outside Jbox, for example by a Docker daemon
        // restart or a host shutdown. Docker retains its name for the exited
        // container, while the retained worktree is the only Jbox state that
        // must survive. Clear that inert runtime object before `docker run`
        // recreates the guest with the same stable session name.
        self.engine.stop(&session.container_name).with_context(|| {
            format!(
                "could not remove stale stopped runtime container for {}; its retained worktrees were left unchanged",
                session.id
            )
        })?;
        if config.git.network && config.git.credentials == "jbox" {
            self.paths.ensure_credentials()?;
        }
        let author = config.git.author.resolve()?;
        self.checkpoint_dirty_worktrees_before_resume(&session)?;
        for repo in &session.repos {
            if let Err(error) = self
                .git
                .prepare_retained_worktree_for_guest(repo, &author)
                .with_context(|| format!("could not prepare retained worktree {}", repo.name))
            {
                self.restore_retained_metadata(&session.repos);
                return Err(error);
            }
        }

        let ssh = self.paths.session_ssh_dir(&session.id);
        self.clear_stale_runtime_sockets(&ssh)?;
        let _ = std::fs::remove_dir_all(&ssh);
        if let Err(error) = self.paths.create_session_ssh(&ssh) {
            self.restore_retained_metadata(&session.repos);
            return Err(error).context("could not create resumed session SSH credentials");
        }
        let ssh_agent_pid = match self.paths.start_session_ssh_agent(&ssh) {
            Ok(pid) => pid,
            Err(error) => {
                self.restore_retained_metadata(&session.repos);
                return Err(error);
            }
        };
        let spec = match self.container_spec(
            &config,
            &session.repos,
            &session.container_name,
            &ssh,
            SessionLaunch {
                image: image.clone(),
                ssh_host: session.ssh_host.clone(),
            },
        ) {
            Ok(spec) => spec,
            Err(error) => {
                self.paths.stop_session_ssh_agent(ssh_agent_pid);
                self.restore_retained_metadata(&session.repos);
                return Err(error);
            }
        };
        let beads_count = beads_workspace_count(&session.repos);
        let port = match self.engine.start(&spec) {
            Ok(port) => port,
            Err(error) => {
                self.paths.stop_session_ssh_agent(ssh_agent_pid);
                self.restore_retained_metadata(&session.repos);
                return Err(error);
            }
        };
        let known_hosts_tag = match self.paths.trust_session_host(
            &session.ssh_host,
            &session.id,
            beads_count,
            config.beads.bootstrap_timeout_seconds,
            || self.engine.is_running(&session.container_name),
        ) {
            Ok(tag) => tag,
            Err(error) => {
                let error = self.ssh_startup_error(&session.container_name, error);
                let _ = self.engine.stop(&session.container_name);
                self.paths.stop_session_ssh_agent(ssh_agent_pid);
                self.restore_retained_metadata(&session.repos);
                return Err(error);
            }
        };
        session.state = SessionState::Running;
        session.ssh_port = port;
        session.ssh_agent_pid = ssh_agent_pid;
        session.known_hosts_tag = known_hosts_tag;
        session.image = image;
        // Guest-only Beads initialization may rewrite tracked metadata after
        // an existing session is resumed. Refresh the narrowly scoped
        // post-bootstrap baseline before exposing the guest to a client.
        for repo in &mut session.repos {
            if repo.beads_snapshot.is_some() || !repo.beads_bootstrap.is_empty() {
                repo.beads_bootstrap = self.git.capture_beads_bootstrap(&repo.worktree);
            }
        }
        self.touch(&mut session)?;
        println!(
            "jbox session {} resumed on {}:{}",
            session.id, session.ssh_host, session.ssh_port
        );
        Ok(())
    }

    /// Recreating isolated guest Git metadata includes a hard reset. Never do
    /// that over agent files. Ordinary changes can instead be checkpointed on
    /// the retained session branches with an explicit confirmation. Validate
    /// every candidate first, so an unresolved sibling operation cannot leave
    /// a partial set of new commits.
    fn checkpoint_dirty_worktrees_before_resume(&self, session: &Session) -> Result<()> {
        let mut changed = Vec::new();
        for repo in &session.repos {
            if self.git.validate_session_checkpoint(repo)? {
                changed.push(repo);
            }
        }
        if changed.is_empty() {
            return Ok(());
        }
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            bail!(
                "cannot resume {}: {} retained worktree(s) have uncommitted changes; run `jbox resume {}` in an interactive terminal to checkpoint them, or commit/stash them manually",
                session.id,
                changed.len(),
                session.id
            );
        }
        println!(
            "Session {} has uncommitted changes in retained worktrees:",
            session.id
        );
        for repo in &changed {
            println!("  - {} ({})", repo.name, repo.worktree.display());
        }
        println!(
            "Resuming recreates guest Git metadata. Jbox can preserve these files by committing them only to their session branch."
        );
        print!(
            "Checkpoint these changes, then resume session {}? [y/N]: ",
            session.id
        );
        io::stdout().flush()?;
        let mut confirmed = String::new();
        io::stdin().read_line(&mut confirmed)?;
        if !matches!(confirmed.trim(), "y" | "Y" | "yes" | "YES") {
            bail!(
                "resume cancelled. No worktree files or branches were changed; commit or stash the retained changes before retrying"
            );
        }
        for repo in changed {
            if self
                .git
                .checkpoint_session_changes_for_resume(repo, &session.id)?
            {
                println!("checkpointed retained changes for {}", repo.name);
            }
        }
        Ok(())
    }

    /// Select a retained session that contains the current repository. A
    /// stopped guest is restarted, while a running one is attached directly.
    /// This makes `jbox resume` useful as an idempotent reconnect command.
    pub fn resume_from_repository(&self, input: &Path) -> Result<()> {
        self.resume_from_repository_with_image_refresh(input, false)
    }

    pub fn resume_from_repository_with_image_refresh(
        &self,
        input: &Path,
        refresh_image: bool,
    ) -> Result<()> {
        let Some((mut session, repo)) =
            self.select_repository_worktree(input, "resume or attach to", None)?
        else {
            return Ok(());
        };
        if session.state == SessionState::Running {
            if refresh_image {
                bail!(
                    "cannot refresh the image of running session {}; stop it first",
                    session.id
                );
            }
            println!(
                "jbox session {} is already running. Attaching to {}.",
                session.id, repo.mount
            );
            return self.attach_session(&mut session, &repo.mount);
        }
        print!("Resume session {}? [y/N]: ", session.id);
        io::stdout().flush()?;
        let mut confirmed = String::new();
        io::stdin().read_line(&mut confirmed)?;
        if !matches!(confirmed.trim(), "y" | "Y" | "yes" | "YES") {
            println!("resume cancelled.");
            return Ok(());
        }
        self.restart_session_with_image_refresh(&session.id, refresh_image)?;
        let mut session = self.load_session(&session.id)?;
        self.attach_session(&mut session, &repo.mount)
    }

    /// Reconnect the most recently active retained workspace for the requested
    /// original repository. The recorded Jcode ID is already scoped to the
    /// selected repository mount, so another repository's conversation cannot
    /// be picked merely because the same VM contains both worktrees.
    /// Returning false allows a first launch to create a new workspace.
    pub fn reconnect_latest_from_repository(&self, input: &Path, attach: bool) -> Result<bool> {
        let repository = Config::repository_root(input)?;
        let Some((selected, repo)) = latest_repository_session(self.state.list()?, &repository)
        else {
            return Ok(false);
        };
        // Reconcile only the selected VM. Launching one repository must not
        // stop or mutate an unrelated project whose Docker daemon restarted.
        let mut session = self.load_session(&selected.id)?;
        if session.sync.is_some() {
            bail!(
                "latest jbox session {} has an unfinished sync; resolve it with `jbox sync --continue` or `jbox sync --abort`, or use `jbox run --new` to create a separate workspace",
                session.id
            );
        }
        match session.state {
            SessionState::Running => {
                println!(
                    "Reusing running jbox session {} for {}.",
                    session.id,
                    repo.source.display()
                );
            }
            SessionState::Stopped => {
                println!(
                    "Restarting retained jbox session {} for {}.",
                    session.id,
                    repo.source.display()
                );
                self.resume(&session.id)?;
                session = self.load_session(&session.id)?;
                start_expiry_watch()?;
            }
        }
        if attach {
            self.attach_session(&mut session, &repo.mount)?;
        } else {
            println!("Use `jbox attach {}` to reconnect to Jcode.", session.id);
        }
        Ok(true)
    }

    fn sessions_for_repository(&self, repository: &Path) -> Result<Vec<(Session, RepoState)>> {
        Ok(self
            .list_sessions()?
            .into_iter()
            .flat_map(|session| {
                let repositories = session
                    .repos
                    .iter()
                    .filter(|repo| repo.source == repository)
                    .cloned()
                    .collect::<Vec<_>>();
                repositories
                    .into_iter()
                    .map(move |repo| (session.clone(), repo))
            })
            .collect())
    }

    /// List every Jbox session, including sessions outside the current project.
    /// This is deliberately explicit at the CLI layer through `jbox ls --all`.
    pub fn list_all(&self) -> Result<()> {
        self.print_sessions("No jbox sessions.", self.list_sessions()?)
    }

    /// List complete development machines that contain the repository selected
    /// by the caller. A multi-repository session appears once and keeps its
    /// full repository list, so the output describes the whole project rather
    /// than only its currently selected checkout.
    pub fn list_from_repository(&self, input: &Path) -> Result<()> {
        let repository = Config::repository_root(input)?;
        let sessions = self.list_sessions_for_repository(&repository)?;
        self.print_sessions(
            &format!("No jbox sessions for {}.", repository.display()),
            sessions,
        )
    }

    fn list_sessions_for_repository(&self, repository: &Path) -> Result<Vec<Session>> {
        Ok(self
            .list_sessions()?
            .into_iter()
            .filter(|session| session.repos.iter().any(|repo| repo.source == repository))
            .collect())
    }

    fn print_sessions(&self, empty_message: &str, sessions: Vec<Session>) -> Result<()> {
        print!("{}", format_session_list(empty_message, &sessions));
        Ok(())
    }

    pub fn status(&self, id: &str, diff: bool) -> Result<()> {
        let session = self.load_session(id)?;
        println!("{} ({:?})", session.id, session.state);
        for repo in &session.repos {
            self.status_repository_worktree(&session, repo, diff)?;
        }
        Ok(())
    }

    pub fn clean(&self, id: Option<&str>, force: bool) -> Result<()> {
        let targets = match id {
            Some(id) => vec![self.load_session(id)?],
            None => self.list_sessions()?,
        };
        for mut session in targets {
            if session.sync.is_some() {
                bail!(
                    "cannot clean {} while synchronization is retained; run `jbox sync --continue` to finish it or `jbox sync --abort` to abandon its paused rebase first",
                    session.id
                );
            }
            if session
                .repos
                .iter()
                .any(|repo| self.host_overlay_path(&session.id, repo).is_file())
            {
                bail!(
                    "cannot clean {} while it has an active host overlay. Run `jbox overlay {} --undo` from each overlaid host repository first",
                    session.id,
                    session.id
                );
            }
            if session
                .repos
                .iter()
                .any(|repo| self.preview_worktree_path(&session.id, repo).is_dir())
            {
                bail!(
                    "cannot clean {} while it has an active host-native preview. Run `jbox accept` to keep it or `jbox preview` from the host repository to discard it first",
                    session.id
                );
            }
            let changed = session.repos.iter().any(|r| {
                self.git
                    .has_uncommitted_or_unmerged_changes(r)
                    .unwrap_or(true)
            });
            if changed && !force {
                println!(
                    "refusing to clean {}: worktrees contain changes or commits. Use `jbox clean {} --force` only after inspecting `jbox status {}`.",
                    session.id, session.id, session.id
                );
                continue;
            }
            if session.state == SessionState::Running {
                self.engine.stop(&session.container_name)?;
                self.paths.stop_session_ssh_agent(session.ssh_agent_pid);
                self.paths.untrust_session_host(&session.known_hosts_tag)?;
                for repo in &session.repos {
                    self.git.restore_and_import_guest_metadata(repo)?;
                }
                session.state = SessionState::Stopped;
            }
            for repo in &session.repos {
                if self.git.remove_transient_beads_gate_lock(repo)? {
                    println!("removed transient Beads lock from {}", repo.name);
                }
                let force_generated_runtime = self.git.requires_safe_worktree_force(repo)?;
                self.git.remove_worktree(
                    &repo.source,
                    &repo.worktree,
                    force || force_generated_runtime,
                )?;
            }
            self.state.remove(&session.id)?;
            let _ = std::fs::remove_dir_all(self.paths.sessions.join(&session.id));
            println!("cleaned {}", session.id);
        }
        Ok(())
    }

    /// Clean the selected entire session. The existing change/commit refusal
    /// remains active unless `--force` was explicitly supplied.
    pub fn clean_from_repository(&self, input: &Path, force: bool) -> Result<()> {
        let Some((session, _)) = self.select_repository_worktree(input, "clean", None)? else {
            return Ok(());
        };
        print!(
            "Clean session {} and remove all {} repository worktrees{}? [y/N]: ",
            session.id,
            session.repos.len(),
            if force { " with --force" } else { "" }
        );
        io::stdout().flush()?;
        let mut confirmed = String::new();
        io::stdin().read_line(&mut confirmed)?;
        if !matches!(confirmed.trim(), "y" | "Y" | "yes" | "YES") {
            println!("clean cancelled.");
            return Ok(());
        }
        self.clean(Some(&session.id), force)
    }

    pub fn expire(&self) -> Result<()> {
        for session in self.list_sessions()? {
            if session.state == SessionState::Running && session.expired() {
                println!("TTL expired: {}", session.id);
                self.stop(&session.id)?;
            }
        }
        Ok(())
    }

    fn ssh_startup_error(&self, container_name: &str, error: anyhow::Error) -> anyhow::Error {
        // Fetch logs even when the guest is still running at the host deadline.
        // Cleanup removes the container, so this must happen before stop().
        let logs = self
            .engine
            .startup_logs(container_name)
            .unwrap_or_else(|error| format!("could not retrieve guest logs: {error:#}"));
        error.context(format!("guest SSH startup failed. Container logs:\n{logs}"))
    }

    fn require_running(&self, session: &Session) -> Result<()> {
        if session.state != SessionState::Running {
            bail!(
                "session {} is {:?}; use `jbox resume {}` to restart its retained workspace",
                session.id,
                session.state,
                session.id
            );
        }
        if !self.engine.is_running(&session.container_name)? {
            bail!(
                "runtime container for {} is no longer running; worktrees were retained safely",
                session.id
            );
        }
        Ok(())
    }
    fn touch(&self, session: &mut Session) -> Result<()> {
        session.last_activity_at = Utc::now();
        self.state.save(session)
    }

    /// A container can exit outside jbox, for example after a Docker daemon
    /// restart. Reconcile that stale persisted state before exposing a session
    /// to a command so status is truthful and the retained worktree can be
    /// resumed normally.
    fn reconcile_runtime_state(&self, session: &mut Session) -> Result<()> {
        if session.state != SessionState::Running
            || self.engine.is_running(&session.container_name)?
        {
            return Ok(());
        }
        // `is_running` is false for an externally stopped Docker container,
        // but Docker still reserves its name. Remove that inert object while
        // reconciling state so a later `jbox resume` can recreate the guest.
        self.engine.stop(&session.container_name)?;
        for repo in &session.repos {
            self.git.restore_and_import_guest_metadata(repo)?;
        }
        // Synthetic lifecycle fixtures have no real host SSH resources.
        #[cfg(test)]
        let cleanup_host_ssh = matches!(self.engine, DockerEngine::Real);
        #[cfg(not(test))]
        let cleanup_host_ssh = true;
        if cleanup_host_ssh {
            self.paths.stop_session_ssh_agent(session.ssh_agent_pid);
            self.paths.untrust_session_host(&session.known_hosts_tag)?;
        }
        session.state = SessionState::Stopped;
        self.state.save(session)?;
        println!(
            "jbox session {} runtime was no longer running. Marked Stopped; worktrees were retained. Run `jbox resume {}` to restart it.",
            session.id, session.id
        );
        Ok(())
    }

    fn load_session(&self, id: &str) -> Result<Session> {
        let mut session = self.state.load(id)?;
        self.reconcile_runtime_state(&mut session)?;
        Ok(session)
    }

    fn list_sessions(&self) -> Result<Vec<Session>> {
        self.state
            .list()?
            .into_iter()
            .map(|mut session| {
                self.reconcile_runtime_state(&mut session)?;
                Ok(session)
            })
            .collect()
    }

    /// Confirm that no container with `name` exists, running or not. Any
    /// inspection failure other than Docker's explicit "No such object" is
    /// treated as unknown so callers preserve mounted storage.
    fn guest_confirmed_absent(&self, name: &str) -> Result<bool> {
        let mut cmd = Command::new("docker");
        cmd.args([
            "inspect",
            "--type",
            "container",
            "--format",
            "{{.Id}}",
            "--",
            name,
        ]);
        let (ok, _, stderr) =
            engine::run_timed_raw(cmd, std::time::Duration::from_secs(10), "docker inspect")?;
        if ok {
            return Ok(false);
        }
        if stderr.contains("No such object") || stderr.contains("No such container") {
            return Ok(true);
        }
        bail!("could not determine whether container {name} exists: {stderr}")
    }

    /// Restore host Git metadata and force-remove worktrees owned by a failed,
    /// never-published initial launch. Returns an error describing every
    /// worktree that could not be fully restored and unregistered, so callers
    /// can preserve the enclosing session directory instead of deleting a
    /// worktree whose Git registration would then dangle.
    ///
    /// Only failed initial launches call this, before publishing a session or
    /// allowing an agent to edit it. Bootstrap can dirty tracked files, which
    /// is why removal is forced. Never use this path for retained sessions,
    /// which must preserve guest work on resume failure.
    fn cleanup_unpublished_worktrees(&self, repos: &[RepoState]) -> Result<()> {
        let mut failures = Vec::new();
        for repo in repos {
            let owned = repo.worktree.starts_with(&self.paths.sessions)
                && !repo
                    .worktree
                    .components()
                    .any(|part| matches!(part, std::path::Component::ParentDir));
            if !owned {
                failures.push(format!(
                    "refused to remove {}: it is outside Jbox session storage",
                    repo.worktree.display()
                ));
                continue;
            }
            // `restore_guest_metadata` deletes the isolated `.git` directory
            // before copying the saved link back. Verify the saved link is a
            // readable regular gitfile first so a failure cannot destroy the
            // only remaining guest history.
            if repo.worktree.join(".git").is_dir() {
                let saved = std::fs::symlink_metadata(&repo.host_gitfile)
                    .ok()
                    .filter(|metadata| metadata.file_type().is_file())
                    .and_then(|_| std::fs::read_to_string(&repo.host_gitfile).ok());
                if !saved.is_some_and(|link| link.starts_with("gitdir: ")) {
                    failures.push(format!(
                        "could not restore host Git metadata for {} ({}): saved host gitfile {} is missing, not a regular file, or unreadable; the isolated .git directory was left intact",
                        repo.name,
                        repo.worktree.display(),
                        repo.host_gitfile.display()
                    ));
                    continue;
                }
            }
            if let Err(error) = self.git.restore_guest_metadata(repo) {
                failures.push(format!(
                    "could not restore host Git metadata for {} ({}): {error:#}",
                    repo.name,
                    repo.worktree.display()
                ));
                continue;
            }
            if let Err(error) = self.git.remove_worktree(&repo.source, &repo.worktree, true) {
                failures.push(format!(
                    "could not unregister worktree {} from {}: {error:#}",
                    repo.worktree.display(),
                    repo.source.display()
                ));
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            bail!(
                "unpublished worktree cleanup was incomplete:\n  {}",
                failures.join("\n  ")
            )
        }
    }

    /// Roll back a failed initial launch whose guest is confirmed absent (or
    /// was never started). The session directory is deleted only when every
    /// owned worktree was restored and unregistered. The original error is
    /// always returned, annotated with recovery guidance when storage remains.
    fn rollback_failed_launch(
        &self,
        session_dir: &Path,
        repos: &[RepoState],
        error: anyhow::Error,
    ) -> anyhow::Error {
        match self.cleanup_unpublished_worktrees(repos) {
            Ok(()) => match std::fs::remove_dir_all(session_dir) {
                Ok(()) => error,
                Err(remove) if remove.kind() == io::ErrorKind::NotFound => error,
                Err(remove) => error.context(format!(
                    "launch failed; worktrees were unregistered but session storage {} could not be removed ({remove}). Remove it manually",
                    session_dir.display()
                )),
            },
            Err(cleanup) => error.context(format!(
                "launch failed and session storage was preserved at {} because rollback was incomplete. {cleanup:#}\nResolve the listed repositories (for example `git -C <source> worktree remove --force <worktree>`), then remove the preserved directory",
                session_dir.display()
            )),
        }
    }

    /// Preserve every owned resource when the guest may still exist and hold
    /// the session worktrees mounted. Nothing is deleted or force-stopped.
    fn preserve_failed_launch(
        &self,
        session_dir: &Path,
        container_name: &str,
        reason: &str,
        error: anyhow::Error,
    ) -> anyhow::Error {
        error.context(format!(
            "launch failed and session storage was preserved at {} because {reason}. Confirm container `{container_name}` is a Jbox guest for this session, remove it with `docker rm -f {container_name}`, verify `docker ps -a --filter name={container_name}` lists nothing, then unregister the worktrees under {} with `git worktree remove --force` and remove the directory",
            session_dir.display(),
            session_dir.join("worktrees").display()
        ))
    }

    fn host_overlay_path(&self, session_id: &str, repo: &RepoState) -> PathBuf {
        self.paths
            .sessions
            .join(session_id)
            .join("runtime/host-overlays")
            .join(format!("{}.patch", repo.name))
    }

    fn preview_worktree_path(&self, session_id: &str, repo: &RepoState) -> PathBuf {
        self.paths
            .sessions
            .join(session_id)
            .join("runtime/host-previews")
            .join(&repo.name)
    }

    fn preview_seed_path(&self, session_id: &str, repo: &RepoState) -> PathBuf {
        self.paths
            .sessions
            .join(session_id)
            .join("runtime/host-previews")
            .join(format!("{}.seed.patch", repo.name))
    }

    fn preview_branch(&self, session_id: &str, repo: &RepoState) -> String {
        format!("jbox/{session_id}/preview/{}", repo.name)
    }

    fn restore_retained_metadata(&self, repos: &[RepoState]) {
        for repo in repos {
            let _ = self.git.restore_guest_metadata(repo);
        }
    }

    /// Shared repository-scoped selector for lifecycle operations. A single
    /// matching worktree is selected directly. Multiple matches retain the
    /// selection UI, so an omitted session never chooses arbitrarily.
    /// Session lifecycle operations remain session-wide and add their own
    /// confirmation.
    fn select_repository_worktree(
        &self,
        input: &Path,
        action: &str,
        required_state: Option<SessionState>,
    ) -> Result<Option<(Session, RepoState)>> {
        let repository = Config::repository_root(input)?;
        let candidates = self
            .sessions_for_repository(&repository)?
            .into_iter()
            .filter(|(session, _)| {
                required_state
                    .as_ref()
                    .is_none_or(|state| session.state == *state)
            })
            .collect::<Vec<_>>();
        if candidates.is_empty() {
            let qualifier = match required_state {
                Some(SessionState::Running) => "running ",
                Some(SessionState::Stopped) => "stopped ",
                None => "",
            };
            bail!(
                "no {qualifier}retained jbox worktrees belong to {}",
                repository.display()
            );
        }
        if let [candidate] = candidates.as_slice() {
            let (session, repo) = candidate;
            println!(
                "Using the only matching jbox worktree for {}: {}  {:?}  {}",
                repository.display(),
                session.id,
                session.state,
                repo.branch
            );
            return Ok(Some(candidate.clone()));
        }
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            bail!(
                "multiple matching jbox worktrees need an interactive terminal; pass an explicit session ID instead"
            );
        }
        println!("Jbox worktrees for {}:", repository.display());
        for (index, (session, repo)) in candidates.iter().enumerate() {
            let change = self.change_label(repo);
            println!(
                "  {}) {}  {:?}  {}  [{}]",
                index + 1,
                session.id,
                session.state,
                repo.branch,
                change
            );
        }
        print!("Select a worktree to {action} (blank cancels): ");
        io::stdout().flush()?;
        let mut selected = String::new();
        io::stdin().read_line(&mut selected)?;
        let selected = selected.trim();
        if selected.is_empty() {
            println!("{action} cancelled.");
            return Ok(None);
        }
        let index: usize = selected
            .parse()
            .context("select a worktree by its displayed number")?;
        if index == 0 || index > candidates.len() {
            bail!("selection must be between 1 and {}", candidates.len());
        }
        Ok(Some(candidates[index - 1].clone()))
    }

    /// A paused host merge has one `MERGE_HEAD`: only sessions whose branch
    /// contains that commit are relevant. Keeping unrelated worktrees out of
    /// this selector makes the recovery action unambiguous in multi-session
    /// repositories.
    fn select_paused_acceptance_worktree(
        &self,
        input: &Path,
        action: &str,
    ) -> Result<Option<(Session, RepoState)>> {
        let repository = Config::repository_root(input)?;
        let Some(merge_head) = self.git.host_merge_head(&repository)? else {
            bail!(
                "no acceptance merge is paused in {}; run `jbox accept --merge` to begin one",
                repository.display()
            );
        };
        let mut candidates = Vec::new();
        for (session, repo) in self.sessions_for_repository(&repository)? {
            if self.git.branch_contains_commit(&repo, &merge_head)? {
                candidates.push((session, repo));
            }
        }
        if candidates.is_empty() {
            bail!(
                "host merge in {} is paused at {} but no retained jbox session branch contains that commit; use `git status` and `git merge --abort` or finish the host merge manually",
                repository.display(),
                merge_head
            );
        }
        if let [candidate] = candidates.as_slice() {
            let (session, repo) = candidate;
            println!(
                "Using the only session matching the paused acceptance in {}: {}  {:?}  {}",
                repository.display(),
                session.id,
                session.state,
                repo.branch
            );
            return Ok(Some(candidate.clone()));
        }
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            bail!(
                "`jbox accept --{action}` found {} matching sessions and needs an interactive terminal",
                candidates.len()
            );
        }
        println!(
            "Paused jbox acceptance for {} at {}:",
            repository.display(),
            &merge_head[..merge_head.len().min(12)]
        );
        for (index, (session, repo)) in candidates.iter().enumerate() {
            println!(
                "  {}) {}  {:?}  {}",
                index + 1,
                session.id,
                session.state,
                repo.branch
            );
        }
        print!("Select the originating session to {action} (blank cancels): ");
        io::stdout().flush()?;
        let mut selected = String::new();
        io::stdin().read_line(&mut selected)?;
        let selected = selected.trim();
        if selected.is_empty() {
            println!("{action} acceptance cancelled. The host merge remains paused.");
            return Ok(None);
        }
        let index: usize = selected
            .parse()
            .context("select a session by its displayed number")?;
        if index == 0 || index > candidates.len() {
            bail!("selection must be between 1 and {}", candidates.len());
        }
        Ok(Some(candidates[index - 1].clone()))
    }

    fn clear_stale_runtime_sockets(&self, ssh: &Path) -> Result<()> {
        let runtime = ssh
            .parent()
            .context("session SSH directory lacks a parent")?
            .join("runtime/jcode");
        for name in ["jbox.sock", "jbox-debug.sock", "jbox.sock.hash"] {
            let path = runtime.join(name);
            if path.exists() {
                std::fs::remove_file(&path).with_context(|| {
                    format!(
                        "could not clear stale Jcode runtime file {}",
                        path.display()
                    )
                })?;
            }
        }
        Ok(())
    }

    fn status_repository_worktree(
        &self,
        session: &Session,
        repo: &RepoState,
        diff: bool,
    ) -> Result<()> {
        let output = if diff {
            self.git.diff_stat(repo)?
        } else {
            self.git.status(repo)?
        };
        println!(
            "\n{} ({:?})\n{} [{}]",
            session.id, session.state, repo.name, repo.branch
        );
        print!("{output}");
        Ok(())
    }

    fn change_label(&self, repo: &RepoState) -> &'static str {
        match self.git.change_state(repo) {
            Ok(git::WorktreeChangeState::Clean) => "clean",
            Ok(git::WorktreeChangeState::Accepted) => "accepted",
            Ok(git::WorktreeChangeState::Changes) => "changes",
            Err(_) => "unavailable",
        }
    }

    fn validate_resume_config(
        &self,
        session: &Session,
        config: &Config,
        primary: &Path,
    ) -> Result<()> {
        let mut expected = vec![ResolvedRepository {
            source: primary.to_path_buf(),
            mount: config.workspace.mount.clone(),
            name: config.project_name(primary),
        }];
        expected.extend(config.resolve_repositories(primary)?);
        config.validate_repositories(&expected)?;
        let matches = expected.len() == session.repos.len()
            && expected
                .iter()
                .zip(&session.repos)
                .all(|(expected, actual)| {
                    expected.source == actual.source
                        && expected.mount == actual.mount
                        && expected.name == actual.name
                });
        if !matches {
            bail!(
                "cannot resume {}: .jbox.toml repository paths or mounts changed since this session was created; inspect and accept/clean the retained worktrees, then create a new session",
                session.id
            );
        }
        let current_policy = config.git.resolved_access_policy()?;
        if current_policy != session.git_access_policy {
            bail!(
                "cannot resume {}: the repository-scoped Git access policy changed since this session was created; inspect or finish the retained session, then create a new session. A future `jbox policy refresh` will provide an explicit reviewed migration path",
                session.id
            );
        }
        Ok(())
    }

    fn next_ssh_host(&self, session_id: &str) -> Result<String> {
        let used = self
            .state
            .list()?
            .into_iter()
            .map(|session| session.ssh_host)
            .collect::<std::collections::HashSet<_>>();
        let start = (session_id.bytes().fold(0u8, u8::wrapping_add) % 253) + 2;
        for offset in 0..253u8 {
            let octet = 2 + ((start - 2 + offset) % 253);
            let candidate = format!("127.0.0.{octet}");
            if !used.contains(&candidate) {
                return Ok(candidate);
            }
        }
        bail!("all dedicated jbox loopback addresses are in use")
    }
}

fn module_loaded(name: &str) -> bool {
    std::fs::read_to_string("/proc/modules")
        .map(|modules| {
            modules
                .lines()
                .any(|line| line.split_whitespace().next() == Some(name))
        })
        .unwrap_or(false)
}

fn github_repository_from_remote_url(url: &str) -> Option<String> {
    let path = url
        .strip_prefix("https://github.com/")
        .or_else(|| url.strip_prefix("http://github.com/"))
        .or_else(|| url.strip_prefix("ssh://git@github.com/"))
        .or_else(|| url.strip_prefix("git@github.com:"))?
        .strip_suffix(".git")
        .unwrap_or_else(|| {
            url.strip_prefix("https://github.com/")
                .or_else(|| url.strip_prefix("http://github.com/"))
                .or_else(|| url.strip_prefix("ssh://git@github.com/"))
                .or_else(|| url.strip_prefix("git@github.com:"))
                .expect("prefix was checked")
        });
    let mut components = path.split('/');
    let owner = components.next()?;
    let repository = components.next()?;
    if components.next().is_some()
        || owner.is_empty()
        || repository.is_empty()
        || ![owner, repository].into_iter().all(|component| {
            component
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        })
    {
        return None;
    }
    Some(format!("{owner}/{repository}"))
}

fn validate_brokered_plan_reference(
    grant: &config::GitRepositoryGrant,
    operation: GitRepositoryOperation,
    reference: Option<&str>,
) -> std::result::Result<(), String> {
    if operation != GitRepositoryOperation::PushBranch {
        return reference
            .is_none()
            .then_some(())
            .ok_or_else(|| format!("operation `{}` does not accept --ref", operation.as_str()));
    }
    let reference =
        reference.ok_or_else(|| "push-branch requires --ref refs/heads/<branch>".to_owned())?;
    if !valid_brokered_ref(reference) {
        return Err("push ref must be a safe refs/heads/<branch> name".into());
    }
    if grant.protected_refs.iter().any(|protected| {
        reference == protected || reference.starts_with(&(protected.clone() + "/"))
    }) {
        return Err(format!(
            "push ref `{reference}` is protected by grant `{}`",
            grant.id
        ));
    }
    if !grant
        .allowed_push_ref_prefixes
        .iter()
        .any(|prefix| reference.starts_with(prefix))
    {
        return Err(format!(
            "push ref `{reference}` is outside grant `{}` allowed_push_ref_prefixes",
            grant.id
        ));
    }
    Ok(())
}

fn valid_brokered_ref(reference: &str) -> bool {
    reference.starts_with("refs/heads/")
        && reference.len() > "refs/heads/".len()
        && !reference.contains("..")
        && !reference.ends_with('.')
        && !reference.ends_with('/')
        && !reference.contains("//")
        && reference
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_' | b'.'))
}

fn current_euid_is_root() -> Result<bool> {
    let status = std::fs::read_to_string("/proc/self/status")
        .context("cannot determine effective user ID from /proc/self/status")?;
    let effective_uid = status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))
        .and_then(|uids| uids.split_whitespace().nth(1))
        .context("cannot determine effective user ID from /proc/self/status")?;
    Ok(effective_uid == "0")
}

fn prime_module_command(is_root: bool, module: &str) -> Command {
    let mut command = Command::new(if is_root { "modprobe" } else { "sudo" });
    if !is_root {
        command.arg("modprobe");
    }
    command.arg(module);
    command
}

fn missing_prime_requirements(
    internet: bool,
    vsock_available: bool,
    vhost_net_available: bool,
) -> Vec<&'static str> {
    let mut missing = Vec::new();
    if !vsock_available {
        missing.push("the VSOCK device");
    }
    if internet && !vhost_net_available {
        missing.push("the vhost_net kernel module");
    }
    missing
}

fn prime_confirmation(input: &str) -> bool {
    matches!(input.trim(), "y" | "Y" | "yes" | "YES")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ImageDockerfileSetting {
    MissingImageTable,
    MissingDockerfile,
    Configured,
}

fn image_dockerfile_setting(path: &Path) -> Result<ImageDockerfileSetting> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read existing configuration {}", path.display()))?;
    let value: toml::Value = toml::from_str(&raw)
        .with_context(|| format!("cannot parse existing configuration {}", path.display()))?;
    let Some(image) = value.get("image") else {
        return Ok(ImageDockerfileSetting::MissingImageTable);
    };
    let Some(image) = image.as_table() else {
        bail!("{} has a non-table `image` value", path.display());
    };
    if image.contains_key("dockerfile") {
        Ok(ImageDockerfileSetting::Configured)
    } else {
        Ok(ImageDockerfileSetting::MissingDockerfile)
    }
}

fn append_default_dockerfile_config(path: &Path) -> Result<()> {
    let mut raw = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read existing configuration {}", path.display()))?;
    if !raw.ends_with('\n') {
        raw.push('\n');
    }
    raw.push_str("\n[image]\ndockerfile = \".jbox/Dockerfile\"\n");
    std::fs::write(path, raw)
        .with_context(|| format!("cannot extend configuration {}", path.display()))
}

fn valid_apt_package(package: &str) -> bool {
    package
        .bytes()
        .next()
        .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        && package
            .bytes()
            .last()
            .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        && package.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'+' | b'.' | b'-')
        })
}

fn jcode_attach_args(
    ssh_host: &str,
    remote_working_dir: &str,
    resume_session: Option<&str>,
) -> Vec<String> {
    let mut args = vec![
        // Keep the checked client version for the lifetime of this attachment.
        "--no-update".into(),
        "--ssh".into(),
        format!("jbox@{ssh_host}"),
        "--ssh-binary".into(),
        "/usr/local/bin/jcode".into(),
        "--ssh-server-socket".into(),
        JCODE_SOCKET.into(),
        "--remote-working-dir".into(),
        remote_working_dir.into(),
    ];
    if let Some(session) = resume_session {
        args.push("--resume".into());
        args.push(session.into());
    }
    args
}

fn jcode_session_start_hook(repos: &[RepoState]) -> String {
    let mut hook = String::from(
        "#!/bin/sh\nset -eu\numask 077\ncase \"${JCODE_HOOK_SESSION_ID:-}\" in\n  ''|*[!A-Za-z0-9_-]*) exit 0 ;;\nesac\ncase \"${JCODE_HOOK_CWD:-}\" in\n",
    );
    for repo in repos {
        hook.push_str("  ");
        hook.push_str(&shell_single_quote(&repo.mount));
        hook.push_str(") out=/home/jbox/.local/share/jcode/");
        hook.push_str(&JboxPaths::jcode_session_marker_name(&repo.mount));
        hook.push_str(" ;;\n");
    }
    hook.push_str(
        "  *) exit 0 ;;\nesac\ntmp=\"${out}.tmp.$$\"\nprintf '%s\\n' \"$JCODE_HOOK_SESSION_ID\" > \"$tmp\"\nmv \"$tmp\" \"$out\"\n",
    );
    hook
}

fn shell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// StateStore::list returns newest activity first. Keep that order while
/// matching the canonical original repository, not a guest worktree or a
/// similarly named project in another directory.
fn latest_repository_session(
    sessions: Vec<Session>,
    repository: &Path,
) -> Option<(Session, RepoState)> {
    sessions.into_iter().find_map(|session| {
        session
            .repos
            .iter()
            .find(|repo| repo.source == repository)
            .cloned()
            .map(|repo| (session, repo))
    })
}

/// An explicit session ID remains convenient after a session-wide operation,
/// but it must not discard the repository context of the invoking terminal.
/// Outside a participating Git repository, retain the historic primary-mount
/// fallback so `jbox attach <session>` remains useful from elsewhere.
fn attachment_mount(session: &Session, input: &Path) -> String {
    Config::repository_root(input)
        .ok()
        .and_then(|repository| {
            session
                .repos
                .iter()
                .find(|repo| repo.source == repository)
                .map(|repo| repo.mount.clone())
        })
        .unwrap_or_else(|| session.repos[0].mount.clone())
}

/// Make an isolated guest unmistakable before its Jcode TUI takes over the
/// terminal. Jcode's supported SSH CLI deliberately has no TUI-theme or
/// header-decoration flag, so jbox owns only terminal chrome outside the TUI.
/// The OSC title remains visible in terminal tabs, multiplexers, and desktop
/// window lists for the duration of the attached client.
fn render_jbox_session_chrome(session_id: &str, mount: &str) -> Result<()> {
    if !io::stdout().is_terminal() {
        return Ok(());
    }
    let session_id = terminal_label(session_id);
    let mount = terminal_label(mount);
    let title = jbox_terminal_title(&session_id, &mount);
    let width = 68;
    let line = "─".repeat(width - 2);
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "\n┌{line}┐")?;
    writeln!(stdout, "│  📦 JBOX GUEST  {session_id}")?;
    writeln!(stdout, "│  Kata-isolated workspace: {mount}")?;
    writeln!(stdout, "└{line}┘")?;
    // BEL terminates OSC 2 across common terminals and tmux/screen pass it
    // through. Labels are strictly sanitized before interpolation.
    write!(stdout, "\x1b]2;{title}\x07")?;
    stdout.flush()?;
    Ok(())
}

/// Session IDs are generated by jbox and guest paths are configuration-
/// validated, but sanitize defensively because OSC payloads must never accept
/// terminal-control characters from persisted state.
fn terminal_label(value: &str) -> String {
    let label = value
        .chars()
        .filter(|character| !character.is_control())
        .take(80)
        .collect::<String>();
    if label.is_empty() {
        "jbox-session".into()
    } else {
        label
    }
}

fn jbox_terminal_title(session_id: &str, mount: &str) -> String {
    format!("[📦 JBOX] {session_id} · {mount}")
}

fn confirm(prompt: &str) -> Result<bool> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        bail!("{prompt} Re-run in an interactive terminal or pass --yes.");
    }
    print!("{prompt} [y/N]: ");
    io::stdout().flush()?;
    let mut confirmed = String::new();
    io::stdin().read_line(&mut confirmed)?;
    Ok(matches!(confirmed.trim(), "y" | "Y" | "yes" | "YES"))
}

fn format_sync_stage(stage: SyncStage) -> &'static str {
    match stage {
        SyncStage::Planned => "planned",
        SyncStage::HostSynchronized => "host synchronized",
        SyncStage::GuestRebased => "guest rebased",
        SyncStage::Accepted => "accepted locally",
        SyncStage::Pushed => "pushed",
    }
}

fn format_session_list(empty_message: &str, sessions: &[Session]) -> String {
    if sessions.is_empty() {
        return format!("{empty_message}\n");
    }

    let mut output = String::from("ID\tSTATE\tLAST ACTIVITY\tREPOSITORIES\tHOST DIRECTORY\n");
    for session in sessions {
        let launch_directory = session
            .launch_directory
            .as_deref()
            .map_or_else(|| "-".into(), |path| path.display().to_string());
        output.push_str(&format!(
            "{}\t{:?}\t{}\t{}\t{}\n",
            session.id,
            session.state,
            session.last_activity_at.format("%Y-%m-%d %H:%M UTC"),
            session
                .repos
                .iter()
                .map(|repo| repo.name.as_str())
                .collect::<Vec<_>>()
                .join(","),
            launch_directory,
        ));
    }
    output
}

fn guest_jcode_config(jcode: &config::Jcode) -> String {
    let mut lines =
        vec!["# Generated for this jbox session. Do not store credentials here.".into()];
    lines.push("[provider]".into());
    for (key, value) in [
        ("default_provider", jcode.default_provider.as_deref()),
        ("default_model", jcode.default_model.as_deref()),
        (
            "openai_reasoning_effort",
            jcode.openai_reasoning_effort.as_deref(),
        ),
        ("openai_service_tier", jcode.openai_service_tier.as_deref()),
        ("openai_transport", jcode.openai_transport.as_deref()),
    ] {
        if let Some(value) = value {
            lines.push(format!("{key} = {}", toml::Value::String(value.into())));
        }
    }
    format!("{}\n", lines.join("\n"))
}

fn init_dockerfile(tools: &[String]) -> String {
    let mut dockerfile = String::from(
        "ARG JBOX_BASE_IMAGE\nFROM ${JBOX_BASE_IMAGE}\n\n# This image extends jbox's Debian-based jcode runtime.\n",
    );
    if tools.is_empty() {
        dockerfile.push_str(
            "# Rust, Python/uv, Node/pnpm, TypeScript, Vite, ESLint, Playwright, CUDA compiler/runtime development tools (GPU access not provided), native build tools, ripgrep, jq, sqlite3, rsync, ShellCheck, rclone, Quarto and ArtCraft CLIs are already installed.\n# Add project-specific tools with a command such as:\n# RUN apt-get update && apt-get install -y --no-install-recommends tree wget && rm -rf /var/lib/apt/lists/*\n",
        );
    } else {
        dockerfile.push_str(
            "RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \\\n",
        );
        for tool in tools {
            dockerfile.push_str(&format!("    {tool} \\\n"));
        }
        dockerfile.push_str("    && rm -rf /var/lib/apt/lists/*\n");
    }
    dockerfile
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    // Restricted to stale-runtime reconciliation fixtures. Real SSH cleanup
    // is skipped there because these synthetic sessions own no SSH resources.
    pub(super) enum TestDockerEngine {
        Real,
        Stale,
    }

    impl TestDockerEngine {
        pub(super) fn startup_logs(&self, name: &str) -> Result<String> {
            match self {
                Self::Real => engine::DockerEngine.startup_logs(name),
                Self::Stale => Ok("synthetic stale runtime".into()),
            }
        }
    }

    impl Engine for TestDockerEngine {
        fn check(&self) -> Result<()> {
            match self {
                Self::Real => engine::DockerEngine.check(),
                Self::Stale => bail!("fake stale engine cannot launch guests"),
            }
        }

        fn start(&self, spec: &ContainerSpec) -> Result<u16> {
            match self {
                Self::Real => engine::DockerEngine.start(spec),
                Self::Stale => bail!("fake stale engine cannot launch guests"),
            }
        }

        fn stop(&self, name: &str) -> Result<()> {
            match self {
                Self::Real => engine::DockerEngine.stop(name),
                Self::Stale => Ok(()),
            }
        }

        fn is_running(&self, name: &str) -> Result<bool> {
            match self {
                Self::Real => engine::DockerEngine.is_running(name),
                Self::Stale => Ok(false),
            }
        }
    }

    fn stale_clean_fixture(root: &Path) -> (App, Session, String, PathBuf) {
        let mut app = test_app(root);
        app.engine = TestDockerEngine::Stale;
        let source = root.join("source");
        fs::create_dir(&source).unwrap();
        git(&source, &["init", "-q"]);
        git(&source, &["config", "user.name", "Test"]);
        git(&source, &["config", "user.email", "test@example.com"]);
        fs::write(source.join("base"), "base\n").unwrap();
        git(&source, &["add", "base"]);
        git(&source, &["commit", "-qm", "base"]);
        let mut session = test_session("stale-clean", source.clone());
        session.state = SessionState::Running;
        let repo = &mut session.repos[0];
        repo.worktree = app.paths.sessions.join(&session.id).join("repo");
        let made = Git
            .add_worktree(&source, &repo.worktree, &session.id, "repo")
            .unwrap();
        repo.branch = made.branch;
        repo.base_commit = made.commit;
        repo.host_gitfile = app.paths.sessions.join(&session.id).join("host-gitfile");
        Git.isolate_guest_metadata(
            &source,
            &repo.worktree,
            &repo.branch,
            &repo.base_commit,
            &repo.host_gitfile,
            &ResolvedGitAuthor {
                name: Some("Guest".into()),
                email: Some("guest@example.com".into()),
            },
        )
        .unwrap();
        fs::write(repo.worktree.join("guest"), "guest change\n").unwrap();
        git(&repo.worktree, &["add", "guest"]);
        git(&repo.worktree, &["commit", "-qm", "guest"]);
        let guest_commit = git(&repo.worktree, &["rev-parse", "HEAD"]);
        let broken_ref = source.join(".git/refs/codex/turn-diffs/test/base");
        fs::create_dir_all(broken_ref.parent().unwrap()).unwrap();
        fs::write(&broken_ref, format!("{}\n", "1".repeat(40))).unwrap();
        app.state.save(&session).unwrap();
        (app, session, guest_commit, broken_ref)
    }

    #[test]
    fn clean_stale_running_session_preserves_guest_commit_with_unrelated_broken_ref() {
        for all in [false, true] {
            let root = tempdir().unwrap();
            let (app, session, guest_commit, broken_ref) = stale_clean_fixture(root.path());
            let repo = &session.repos[0];
            let host_head = git(&repo.source, &["rev-parse", "HEAD"]);
            let host_branch = git(&repo.source, &["symbolic-ref", "HEAD"]);
            fs::write(repo.source.join("host-only"), "keep host file\n").unwrap();
            let host_status = git(&repo.source, &["status", "--porcelain"]);

            app.clean(if all { None } else { Some(&session.id) }, true)
                .unwrap();

            assert_eq!(
                git(&repo.source, &["rev-parse", &repo.branch]),
                guest_commit
            );
            assert_eq!(
                git(&repo.source, &["show", &format!("{}:guest", repo.branch)]),
                "guest change"
            );
            assert_eq!(git(&repo.source, &["rev-parse", "HEAD"]), host_head);
            assert_eq!(git(&repo.source, &["symbolic-ref", "HEAD"]), host_branch);
            assert_eq!(git(&repo.source, &["status", "--porcelain"]), host_status);
            assert_eq!(
                fs::read_to_string(repo.source.join("host-only")).unwrap(),
                "keep host file\n"
            );
            assert!(!repo.source.join("guest").exists());
            assert_eq!(
                fs::read_to_string(&broken_ref).unwrap(),
                format!("{}\n", "1".repeat(40))
            );
            assert!(app.state.list().unwrap().is_empty());
            assert!(!repo.worktree.exists());
            assert!(!app.paths.sessions.join(&session.id).exists());
            assert!(
                !git(&repo.source, &["worktree", "list", "--porcelain"])
                    .contains(repo.worktree.to_str().unwrap())
            );
        }
    }

    #[test]
    fn clean_stale_running_session_retains_isolated_workspace_when_guest_object_missing() {
        for all in [false, true] {
            let root = tempdir().unwrap();
            let (app, session, guest_commit, broken_ref) = stale_clean_fixture(root.path());
            let repo = &session.repos[0];
            let guest_blob = git(&repo.worktree, &["rev-parse", "HEAD:guest"]);
            let missing_object = repo
                .worktree
                .join(".git/objects")
                .join(&guest_blob[..2])
                .join(&guest_blob[2..]);
            assert!(missing_object.is_file());
            fs::remove_file(missing_object).unwrap();
            fs::write(repo.worktree.join("uncommitted"), "retain me\n").unwrap();
            let host_head = git(&repo.source, &["rev-parse", "HEAD"]);

            assert!(
                app.clean(if all { None } else { Some(&session.id) }, true)
                    .is_err()
            );

            assert_eq!(
                app.state.load(&session.id).unwrap().state,
                SessionState::Running
            );
            assert!(repo.worktree.join(".git").is_dir());
            assert!(repo.host_gitfile.is_file());
            assert_eq!(git(&repo.worktree, &["rev-parse", "HEAD"]), guest_commit);
            assert_eq!(
                fs::read_to_string(repo.worktree.join("guest")).unwrap(),
                "guest change\n"
            );
            assert_eq!(
                fs::read_to_string(repo.worktree.join("uncommitted")).unwrap(),
                "retain me\n"
            );
            assert_eq!(git(&repo.source, &["rev-parse", "HEAD"]), host_head);
            assert_eq!(
                git(&repo.source, &["rev-parse", &repo.branch]),
                repo.base_commit
            );
            assert!(broken_ref.is_file());
        }
    }

    fn test_app(root: &Path) -> App {
        let data = root.join("jbox-data");
        let paths = JboxPaths {
            cache: root.join("jbox-cache"),
            sessions: data.join("sessions"),
            credentials: data.join("credentials"),
            data,
        };
        App {
            state: StateStore::new(paths.clone()),
            paths,
            git: Git,
            engine: DockerEngine,
        }
    }

    #[test]
    fn unsupported_gpu_create_and_resume_fail_before_workspace_or_image_changes() {
        let root = tempdir().unwrap();
        let source = root.path().join("source");
        fs::create_dir(&source).unwrap();
        git(&source, &["init", "-q"]);
        fs::write(
            source.join(".jbox.toml"),
            "version = 1\n[gpu]\nexperimental_vfio = true\npci_bdf = '0000:01:00.0'\n",
        )
        .unwrap();
        let mut app = test_app(root.path());
        app.engine = TestDockerEngine::Stale;
        let before = git(&source, &["status", "--porcelain"]);
        let error = app.create(&source, false, &source).unwrap_err();
        assert!(format!("{error:#}").contains("unknown field `gpu`"));
        assert!(!app.paths.data.exists());
        assert!(!app.paths.cache.exists());
        assert_eq!(git(&source, &["status", "--porcelain"]), before);

        let session = test_session("gpu-policy", source.clone());
        app.state.save(&session).unwrap();
        let session_path = app.paths.sessions.join(&session.id);
        let entries_before = fs::read_dir(&session_path).unwrap().count();
        // Image refresh must not build or mutate anything before policy refusal.
        let error = app
            .restart_session_with_image_refresh(&session.id, true)
            .unwrap_err();
        assert!(format!("{error:#}").contains("unknown field `gpu`"));
        assert_eq!(fs::read_dir(&session_path).unwrap().count(), entries_before);
        assert!(!app.paths.cache.exists());
        assert!(!session.repos[0].worktree.exists());
        assert_eq!(
            app.load_session(&session.id).unwrap().state,
            SessionState::Stopped
        );
        assert_eq!(git(&source, &["status", "--porcelain"]), before);
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {} failed in {}: {}",
            args.join(" "),
            dir.display(),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().into()
    }

    #[test]
    fn prime_invokes_each_module_separately_with_or_without_sudo() {
        for (is_root, program, prefix) in [
            (true, "modprobe", Vec::<&str>::new()),
            (false, "sudo", vec!["modprobe"]),
        ] {
            for module in ["vhost_vsock", "vhost_net"] {
                let command = prime_module_command(is_root, module);
                assert_eq!(command.get_program(), program);
                let arguments = command
                    .get_args()
                    .map(|arg| arg.to_string_lossy().into_owned())
                    .collect::<Vec<_>>();
                let expected = prefix
                    .iter()
                    .copied()
                    .chain(std::iter::once(module))
                    .collect::<Vec<_>>();
                assert_eq!(arguments, expected);
            }
        }
    }

    #[test]
    fn prime_prompt_requires_only_the_modules_needed_by_the_session() {
        assert!(missing_prime_requirements(true, true, true).is_empty());
        assert_eq!(
            missing_prime_requirements(true, false, false),
            ["the VSOCK device", "the vhost_net kernel module"]
        );
        assert_eq!(
            missing_prime_requirements(false, true, false),
            Vec::<&str>::new()
        );
        assert!(prime_confirmation("yes\n"));
        assert!(prime_confirmation("Y"));
        assert!(!prime_confirmation("yesterday"));
        assert!(!prime_confirmation(""));
    }

    #[test]
    fn resume_config_rejects_changed_frozen_git_access_policy() {
        let root = tempfile::tempdir().unwrap();
        git(root.path(), &["init"]);
        std::fs::write(
            root.path().join(".jbox.toml"),
            r#"
version = 1

[git]
network = true
credentials = "none"

[[git.credential_profiles]]
name = "project-maintainer"
account = "jbox-project-bot"
expected_contents = "write"
expected_pull_requests = "write"
expected_actions = "read"

[[git.repository_grants]]
id = "project-maintainer"
repository = "bwbioinfo/jbox"
remote = "origin"
credential_profile = "project-maintainer"
git = "write"
pull_requests = "write"
actions = "read"
checks = "read"
allowed_operations = ["fetch", "push-branch", "pr-create", "pr-update", "ci-view"]
allowed_push_ref_prefixes = ["refs/heads/jbox/"]
protected_refs = ["refs/heads/main"]
merge = "user-confirmed"
"#,
        )
        .unwrap();
        let (config, primary) = Config::load(root.path()).unwrap();
        let mut session = test_session("policy", primary.clone());
        session.config_path = config.path.clone();
        session.repos[0].name = config.project_name(&primary);
        session.repos[0].mount = config.workspace.mount.clone();
        session.git_access_policy = config.git.resolved_access_policy().unwrap();

        let paths = JboxPaths {
            data: root.path().join("jbox-data"),
            cache: root.path().join("jbox-cache"),
            sessions: root.path().join("jbox-data/sessions"),
            credentials: root.path().join("jbox-data/credentials"),
        };
        let app = App {
            state: StateStore::new(paths.clone()),
            paths,
            git: Git,
            engine: DockerEngine,
        };
        assert!(
            app.validate_resume_config(&session, &config, &primary)
                .is_ok()
        );

        let mut changed = config.clone();
        changed.git.repository_grants[0].force_push = true;
        assert!(
            app.validate_resume_config(&session, &changed, &primary)
                .is_err()
        );
    }

    fn test_session(id: &str, source: PathBuf) -> Session {
        let now = Utc::now();
        Session {
            version: 1,
            id: id.into(),
            state: SessionState::Stopped,
            container_name: format!("jbox-{id}"),
            ssh_host: "127.0.0.2".into(),
            ssh_port: 22,
            ssh_agent_pid: 0,
            known_hosts_tag: format!("# jbox:{id}"),
            created_at: now,
            last_activity_at: now,
            ttl_seconds: 86_400,
            config_path: source.join(".jbox.toml"),
            launch_directory: Some(source.clone()),
            image: "test".into(),
            repos: vec![RepoState {
                name: "repo".into(),
                worktree: source.join("worktree"),
                mount: "/workspace/repo".into(),
                branch: format!("jbox/{id}/repo"),
                base_commit: "deadbeef".into(),
                host_gitfile: source.join("host-gitfile"),
                beads_snapshot: None,
                beads_bootstrap: Vec::new(),
                source,
            }],
            jcode_default_provider: None,
            jcode_default_model: None,
            git_access_policy: None,
            brokered_plans: Vec::new(),
            sync: None,
        }
    }

    #[test]
    fn reconnect_selects_latest_retained_conversation_only_for_its_repository() {
        let temp = tempdir().unwrap();
        let app = test_app(temp.path());
        let first = temp.path().join("first");
        let second = temp.path().join("second");
        let third = temp.path().join("third");
        std::fs::create_dir_all(first.join("nested")).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        std::fs::create_dir_all(&third).unwrap();
        git(&first, &["init", "-q"]);
        git(&second, &["init", "-q"]);
        git(&third, &["init", "-q"]);

        let mut older = test_session("older", first.clone());
        older.last_activity_at = Utc::now() - chrono::Duration::minutes(10);
        let mut recent = test_session("recent", first.clone());
        recent.state = SessionState::Running;
        recent.last_activity_at = Utc::now() - chrono::Duration::minutes(2);
        let mut unrelated = test_session("unrelated", second.clone());
        unrelated.last_activity_at = Utc::now();
        for session in [&older, &recent, &unrelated] {
            app.state.save(session).unwrap();
        }
        app.paths
            .save_last_jcode_session_id("older", "/workspace/repo", "session_older_123")
            .unwrap();
        app.paths
            .save_last_jcode_session_id("recent", "/workspace/repo", "session_recent_456")
            .unwrap();
        app.paths
            .save_last_jcode_session_id("unrelated", "/workspace/repo", "session_other_789")
            .unwrap();

        let root = Config::repository_root(&first.join("nested")).unwrap();
        let (chosen, repo) = latest_repository_session(app.state.list().unwrap(), &root).unwrap();
        assert_eq!(chosen.id, "recent");
        assert_eq!(chosen.state, SessionState::Running);
        assert_eq!(repo.source, first);
        assert_eq!(
            app.repository_jcode_session_id(&chosen, &repo.mount)
                .as_deref(),
            Some("session_recent_456")
        );
        assert_eq!(
            jcode_attach_args(
                "127.0.0.2",
                &repo.mount,
                app.repository_jcode_session_id(&chosen, &repo.mount)
                    .as_deref()
            )
            .last()
            .map(String::as_str),
            Some("session_recent_456")
        );
        let (other, _) = latest_repository_session(app.state.list().unwrap(), &second).unwrap();
        assert_eq!(other.id, "unrelated");
        let (stopped, stopped_repo) = latest_repository_session(vec![older], &root).unwrap();
        assert_eq!(stopped.state, SessionState::Stopped);
        assert_eq!(
            app.repository_jcode_session_id(&stopped, &stopped_repo.mount),
            Some("session_older_123".into())
        );
        assert!(latest_repository_session(app.state.list().unwrap(), temp.path()).is_none());
        assert!(!app.reconnect_latest_from_repository(&third, false).unwrap());
        assert_eq!(app.state.list().unwrap().len(), 3);
    }

    #[test]
    fn reconnect_uses_the_selected_repository_mount_in_a_shared_vm() {
        let temp = tempdir().unwrap();
        let app = test_app(temp.path());
        let primary = temp.path().join("primary");
        let sibling = temp.path().join("sibling");
        let mut session = test_session("shared", primary);
        let mut sibling_repo = session.repos[0].clone();
        sibling_repo.source = sibling.clone();
        sibling_repo.mount = "/workspace/sibling".into();
        session.repos.push(sibling_repo);
        app.paths
            .save_last_jcode_session_id(&session.id, "/workspace/repo", "session_primary_123")
            .unwrap();
        app.paths
            .save_last_jcode_session_id(&session.id, "/workspace/sibling", "session_sibling_456")
            .unwrap();

        let (selected, repo) = latest_repository_session(vec![session], &sibling).unwrap();
        assert_eq!(repo.mount, "/workspace/sibling");
        assert_eq!(
            app.repository_jcode_session_id(&selected, &repo.mount),
            Some("session_sibling_456".into())
        );
    }

    #[test]
    fn brokered_plan_enforces_exact_remote_operation_and_ref_rules_without_network() {
        let temp = tempdir().unwrap();
        git(temp.path(), &["init"]);
        git(
            temp.path(),
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/bwbioinfo/jbox.git",
            ],
        );
        let app = test_app(temp.path());
        let mut session = test_session("brokered", temp.path().to_path_buf());
        session.repos[0].name = "jbox".into();
        session.git_access_policy = Some(config::ResolvedGitAccessPolicy {
            version: 1,
            digest: "test-policy".into(),
            credential_profiles: vec![],
            repository_grants: vec![config::GitRepositoryGrant {
                id: "maintainer".into(),
                repository: "bwbioinfo/jbox".into(),
                remote: Some("origin".into()),
                credential_profile: "maintainer".into(),
                delivery: GitCredentialDelivery::Brokered,
                git: config::GitCapability::Write,
                pull_requests: config::GitCapability::Write,
                actions: config::GitCapability::Read,
                checks: config::GitCapability::Read,
                allowed_operations: vec![GitRepositoryOperation::PushBranch],
                allowed_push_ref_prefixes: vec!["refs/heads/jbox/".into()],
                protected_refs: vec!["refs/heads/main".into()],
                force_push: false,
                merge: config::GitMergePolicy::UserConfirmed,
            }],
        });
        app.state.save(&session).unwrap();

        app.plan_brokered_action(
            "brokered",
            "jbox",
            "origin",
            "push-branch",
            Some("refs/heads/jbox/feature"),
        )
        .unwrap();
        app.plan_brokered_action(
            "brokered",
            "jbox",
            "origin",
            "push-branch",
            Some("refs/heads/main"),
        )
        .unwrap();
        app.plan_brokered_action("brokered", "jbox", "origin", "pr-create", None)
            .unwrap();

        let plans = app.state.load("brokered").unwrap().brokered_plans;
        assert_eq!(plans.len(), 3);
        assert!(plans[0].allowed);
        assert_eq!(plans[0].repository, "bwbioinfo/jbox");
        assert_eq!(
            plans[0].remote_url.as_deref(),
            Some("https://github.com/bwbioinfo/jbox.git")
        );
        assert!(!plans[1].allowed);
        assert!(plans[1].reason.contains("protected"));
        assert!(!plans[2].allowed);
        assert!(plans[2].reason.contains("does not allow operation"));
    }

    #[test]
    fn brokered_plan_recognizes_only_exact_github_repository_urls() {
        assert_eq!(
            github_repository_from_remote_url("git@github.com:bwbioinfo/jbox.git"),
            Some("bwbioinfo/jbox".into())
        );
        assert_eq!(
            github_repository_from_remote_url("ssh://git@github.com/bwbioinfo/jbox"),
            Some("bwbioinfo/jbox".into())
        );
        assert_eq!(
            github_repository_from_remote_url("https://github.com/bwbioinfo/jbox/extra"),
            None
        );
        assert_eq!(
            github_repository_from_remote_url("https://github.example/bwbioinfo/jbox"),
            None
        );
    }

    fn sync_test_repo(root: &Path, name: &str, session_id: &str) -> RepoState {
        let remote = root.join(format!("{name}.git"));
        let source = root.join(format!("{name}-source"));
        let worktree = root.join(format!("{name}-worktree"));
        std::fs::create_dir(&source).unwrap();
        Command::new("git")
            .args(["init", "--bare", remote.to_str().unwrap()])
            .status()
            .unwrap();
        git(&source, &["init"]);
        git(&source, &["config", "user.email", "test@example.com"]);
        git(&source, &["config", "user.name", "Test"]);
        std::fs::write(source.join("base"), "base\n").unwrap();
        git(&source, &["add", "."]);
        git(&source, &["commit", "-m", "base"]);
        git(
            &source,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        git(&source, &["push", "-u", "origin", "HEAD"]);
        let made = Git
            .add_worktree(&source, &worktree, session_id, name)
            .unwrap();

        // A host-only commit exercises host pull --rebase rather than only a
        // trivial fast-forward. It is intentionally not pushed yet.
        std::fs::write(source.join("host"), "host\n").unwrap();
        git(&source, &["add", "."]);
        git(&source, &["commit", "-m", "host"]);

        // Advance the configured upstream through an independent checkout.
        let writer = root.join(format!("{name}-writer"));
        git(
            root,
            &["clone", remote.to_str().unwrap(), writer.to_str().unwrap()],
        );
        git(&writer, &["config", "user.email", "test@example.com"]);
        git(&writer, &["config", "user.name", "Test"]);
        std::fs::write(writer.join("upstream"), "upstream\n").unwrap();
        git(&writer, &["add", "."]);
        git(&writer, &["commit", "-m", "upstream"]);
        git(&writer, &["push"]);

        std::fs::write(worktree.join("guest"), "guest\n").unwrap();
        git(&worktree, &["add", "."]);
        git(&worktree, &["commit", "-m", "guest"]);

        RepoState {
            name: name.into(),
            source,
            worktree,
            mount: format!("/workspace/{name}"),
            branch: made.branch,
            base_commit: made.commit,
            host_gitfile: root.join(format!("{name}-host-gitfile")),
            beads_snapshot: None,
            beads_bootstrap: Vec::new(),
        }
    }

    #[test]
    fn sync_rebases_accepts_and_pushes_every_project_repository() {
        let root = tempdir().unwrap();
        let app = test_app(root.path());
        let first = sync_test_repo(root.path(), "first", "sync-session");
        let second = sync_test_repo(root.path(), "second", "sync-session");
        let mut session = test_session("sync-session", first.source.clone());
        session.repos = vec![first.clone(), second.clone()];

        let (progress, problems) = app.sync_plan(&session, false, false).unwrap();
        assert!(problems.is_empty(), "{problems:#?}");
        assert_eq!(progress.repositories.len(), 2);
        session.sync = Some(progress);
        app.state.save(&session).unwrap();

        app.sync_host_branches(&mut session).unwrap();
        app.sync_guest_worktrees(&mut session).unwrap();
        app.sync_accept(&mut session).unwrap();
        app.sync_push(&mut session).unwrap();

        for repo in [&first, &second] {
            assert_eq!(
                Git.head(&repo.source).unwrap(),
                git(&repo.source, &["rev-parse", "@{upstream}"])
            );
            for file in ["host", "upstream", "guest"] {
                assert!(
                    repo.source.join(file).is_file(),
                    "{} missing {file}",
                    repo.name
                );
            }
        }
        assert!(
            session
                .sync
                .as_ref()
                .unwrap()
                .repositories
                .iter()
                .all(|entry| entry.stage == SyncStage::Pushed)
        );
    }

    #[test]
    fn sync_checkpoint_mode_plans_and_commits_visible_guest_changes_before_rebase() {
        let root = tempdir().unwrap();
        let app = test_app(root.path());
        let repo = sync_test_repo(root.path(), "checkpoint", "checkpoint-session");
        std::fs::write(repo.worktree.join("uncommitted"), "preserve me\n").unwrap();
        let mut session = test_session("checkpoint-session", repo.source.clone());
        session.repos = vec![repo.clone()];

        let (progress, problems) = app.sync_plan(&session, true, false).unwrap();
        assert!(problems.is_empty(), "{problems:#?}");
        session.sync = Some(progress);
        app.checkpoint_sync_worktrees(&mut session).unwrap();
        assert!(!app.git.validate_session_checkpoint(&repo).unwrap());
        assert!(repo.worktree.join("uncommitted").is_file());
    }

    #[test]
    fn sync_continuation_rebases_an_accepted_branch_after_a_push_race() {
        let root = tempdir().unwrap();
        let app = test_app(root.path());
        let repo = sync_test_repo(root.path(), "race", "race-session");
        let mut session = test_session("race-session", repo.source.clone());
        session.repos = vec![repo.clone()];
        let (progress, problems) = app.sync_plan(&session, false, false).unwrap();
        assert!(problems.is_empty(), "{problems:#?}");
        session.sync = Some(progress);

        app.sync_host_branches(&mut session).unwrap();
        app.sync_guest_worktrees(&mut session).unwrap();
        app.sync_accept(&mut session).unwrap();
        assert_eq!(
            session.sync.as_ref().unwrap().repositories[0].stage,
            SyncStage::Accepted
        );

        // A different client advances the remote after Jbox accepted locally
        // but before it can push. Continuation must rebase the host and align
        // the clean, already-accepted guest branch without duplicating commits.
        let writer = root.path().join("race-writer");
        std::fs::write(writer.join("later"), "later\n").unwrap();
        git(&writer, &["add", "."]);
        git(&writer, &["commit", "-m", "later"]);
        git(&writer, &["push"]);

        app.sync_host_branches(&mut session).unwrap();
        app.sync_push(&mut session).unwrap();
        assert_eq!(
            Git.head(&repo.source).unwrap(),
            git(&repo.source, &["rev-parse", "@{upstream}"])
        );
        assert_eq!(
            Git.head(&repo.worktree).unwrap(),
            Git.head(&repo.source).unwrap()
        );
        for file in ["host", "upstream", "guest", "later"] {
            assert!(repo.source.join(file).is_file(), "missing {file}");
        }
    }

    #[test]
    fn retained_sync_blocks_resume_and_clean_until_explicit_recovery() {
        let root = tempdir().unwrap();
        let app = test_app(root.path());
        let source = root.path().join("source");
        let mut session = test_session("retained-sync", source);
        session.sync = Some(SyncProgress {
            checkpoint: false,
            restart_guest: false,
            repositories: Vec::new(),
        });
        app.state.save(&session).unwrap();

        assert!(
            app.resume(&session.id)
                .unwrap_err()
                .to_string()
                .contains("synchronization is retained")
        );
        assert!(
            app.clean(Some(&session.id), false)
                .unwrap_err()
                .to_string()
                .contains("synchronization is retained")
        );
    }

    #[test]
    fn repository_accept_lists_only_sessions_for_the_current_repository() {
        let temp = tempdir().unwrap();
        let app = test_app(temp.path());
        let current = temp.path().join("current");
        let other = temp.path().join("other");
        app.state
            .save(&test_session("current-session", current.clone()))
            .unwrap();
        app.state
            .save(&test_session("other-session", other))
            .unwrap();

        let candidates = app.sessions_for_repository(&current).unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].0.id, "current-session");
    }

    #[test]
    fn repository_list_shows_complete_matching_sessions_only() {
        let temp = tempdir().unwrap();
        let app = test_app(temp.path());
        let current = temp.path().join("current");
        let other = temp.path().join("other");
        let mut project = test_session("project-session", current.clone());
        project.repos.push(RepoState {
            name: "sibling".into(),
            source: other.clone(),
            worktree: temp.path().join("sibling-worktree"),
            mount: "/workspace/sibling".into(),
            branch: "jbox/project-session/sibling".into(),
            base_commit: "deadbeef".into(),
            host_gitfile: temp.path().join("sibling-gitfile"),
            beads_snapshot: None,
            beads_bootstrap: Vec::new(),
        });
        app.state.save(&project).unwrap();
        app.state
            .save(&test_session(
                "unrelated-session",
                temp.path().join("unrelated"),
            ))
            .unwrap();

        let listed = app.list_sessions_for_repository(&current).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, "project-session");
        assert_eq!(listed[0].repos.len(), 2);
        assert_eq!(app.list_sessions().unwrap().len(), 2);
    }

    #[test]
    fn session_list_shows_launch_directory_and_handles_legacy_sessions() {
        let temp = tempdir().unwrap();
        let launch_directory = temp.path().join("launched-here");
        let current = temp.path().join("current");
        let mut current_session = test_session("current-session", current);
        current_session.launch_directory = Some(launch_directory.clone());

        let legacy_json =
            serde_json::to_value(test_session("legacy-session", temp.path().join("legacy")))
                .unwrap();
        let mut legacy_json = legacy_json;
        legacy_json
            .as_object_mut()
            .unwrap()
            .remove("launch_directory");
        let legacy_session = serde_json::from_value::<Session>(legacy_json).unwrap();
        assert!(legacy_session.launch_directory.is_none());

        let output = format_session_list("No jbox sessions.", &[current_session, legacy_session]);
        assert!(output.starts_with("ID\tSTATE\tLAST ACTIVITY\tREPOSITORIES\tHOST DIRECTORY\n"));
        assert!(output.contains(&format!("\t{}\n", launch_directory.display())));
        assert!(output.contains("legacy-session\tStopped"));
        assert!(output.contains("\t-\n"));
    }

    #[test]
    fn failed_initial_bootstrap_unregisters_dirty_owned_worktrees_only() {
        let temp = tempdir().unwrap();
        let app = test_app(temp.path());
        let source = temp.path().join("source");
        std::fs::create_dir_all(&source).unwrap();
        git(&source, &["init", "-q"]);
        git(&source, &["config", "user.name", "Test"]);
        git(&source, &["config", "user.email", "test@example.invalid"]);
        std::fs::write(source.join("tracked"), "original\n").unwrap();
        git(&source, &["add", "tracked"]);
        git(&source, &["commit", "-qm", "base"]);
        std::fs::write(source.join("tracked"), "host changes stay\n").unwrap();
        let worktree = app.paths.sessions.join("failed/worktrees/source");
        std::fs::create_dir_all(worktree.parent().unwrap()).unwrap();
        let created = app
            .git
            .add_worktree(&source, &worktree, "failed", "source")
            .unwrap();
        let mut repo = test_session("failed", source.clone()).repos.remove(0);
        repo.worktree = worktree.clone();
        repo.branch = created.branch;
        repo.base_commit = created.commit;
        repo.host_gitfile = temp.path().join("saved.git");
        app.git
            .isolate_guest_metadata(
                &source,
                &worktree,
                &repo.branch,
                &repo.base_commit,
                &repo.host_gitfile,
                &config::ResolvedGitAuthor::default(),
            )
            .unwrap();
        std::fs::write(worktree.join("tracked"), "bootstrap changes\n").unwrap();
        std::fs::write(worktree.join("untracked"), "bootstrap state\n").unwrap();
        app.cleanup_unpublished_worktrees(std::slice::from_ref(&repo))
            .unwrap();
        assert!(!worktree.exists());
        assert_eq!(
            git(&source, &["worktree", "list", "--porcelain"])
                .matches("worktree ")
                .count(),
            1
        );
        assert_eq!(
            std::fs::read_to_string(source.join("tracked")).unwrap(),
            "host changes stay\n"
        );
        // Even accidental reuse of this private helper must not force-remove
        // a repository outside the unpublished session-storage boundary.
        repo.worktree = source.clone();
        let error = app.cleanup_unpublished_worktrees(&[repo]).unwrap_err();
        assert!(format!("{error:#}").contains("outside Jbox session storage"));
        assert!(source.join("tracked").exists());
    }

    /// Build a fresh, isolated session worktree as initial launch would.
    fn isolated_unpublished_repo(app: &App, root: &Path, session: &str) -> (RepoState, PathBuf) {
        let source = root.join("source");
        std::fs::create_dir_all(&source).unwrap();
        git(&source, &["init", "-q"]);
        git(&source, &["config", "user.name", "Test"]);
        git(&source, &["config", "user.email", "test@example.invalid"]);
        std::fs::write(source.join("tracked"), "original\n").unwrap();
        git(&source, &["add", "tracked"]);
        git(&source, &["commit", "-qm", "base"]);
        let session_dir = app.paths.sessions.join(session);
        let worktree = session_dir.join("worktrees/source");
        std::fs::create_dir_all(worktree.parent().unwrap()).unwrap();
        let created = app
            .git
            .add_worktree(&source, &worktree, session, "source")
            .unwrap();
        let mut repo = test_session(session, source).repos.remove(0);
        repo.worktree = worktree;
        repo.branch = created.branch;
        repo.base_commit = created.commit;
        repo.host_gitfile = session_dir.join("host-gitfiles/source.git");
        app.git
            .isolate_guest_metadata(
                &repo.source,
                &repo.worktree,
                &repo.branch,
                &repo.base_commit,
                &repo.host_gitfile,
                &config::ResolvedGitAuthor::default(),
            )
            .unwrap();
        (repo, session_dir)
    }

    fn registered_worktrees(source: &Path) -> usize {
        git(source, &["worktree", "list", "--porcelain"])
            .matches("worktree ")
            .count()
    }

    #[test]
    fn failed_metadata_restore_preserves_session_storage_and_registration() {
        let temp = tempdir().unwrap();
        let app = test_app(temp.path());
        let (mut repo, session_dir) = isolated_unpublished_repo(&app, temp.path(), "restore");
        // Losing the saved host gitfile makes restoration impossible.
        repo.host_gitfile = temp.path().join("missing.git");
        let error = app.rollback_failed_launch(
            &session_dir,
            std::slice::from_ref(&repo),
            anyhow::anyhow!("original launch failure"),
        );
        let message = format!("{error:#}");
        assert!(message.contains("original launch failure"), "{message}");
        assert!(
            message.contains("session storage was preserved"),
            "{message}"
        );
        assert!(
            message.contains("could not restore host Git metadata"),
            "{message}"
        );
        assert!(session_dir.exists());
        assert!(repo.worktree.join(".git").is_dir());
        assert!(repo.worktree.join(".git/HEAD").is_file());
        assert_eq!(registered_worktrees(&repo.source), 2);
    }

    #[test]
    fn failed_worktree_removal_preserves_session_storage() {
        let temp = tempdir().unwrap();
        let app = test_app(temp.path());
        let (mut repo, session_dir) = isolated_unpublished_repo(&app, temp.path(), "remove");
        let real_source = repo.source.clone();
        // Metadata restores, but `git worktree remove` cannot run in a
        // non-repository, so the registration must not be orphaned.
        let bogus = temp.path().join("not-a-repo");
        std::fs::create_dir_all(&bogus).unwrap();
        repo.source = bogus;
        let error = app.rollback_failed_launch(
            &session_dir,
            std::slice::from_ref(&repo),
            anyhow::anyhow!("original launch failure"),
        );
        let message = format!("{error:#}");
        assert!(message.contains("original launch failure"), "{message}");
        assert!(
            message.contains("could not unregister worktree"),
            "{message}"
        );
        assert!(session_dir.exists());
        assert!(repo.worktree.exists());
        assert_eq!(registered_worktrees(&real_source), 2);
    }

    #[test]
    fn complete_rollback_removes_session_storage_and_keeps_original_error() {
        let temp = tempdir().unwrap();
        let app = test_app(temp.path());
        let (repo, session_dir) = isolated_unpublished_repo(&app, temp.path(), "complete");
        std::fs::write(repo.worktree.join("tracked"), "dirty bootstrap\n").unwrap();
        let error = app.rollback_failed_launch(
            &session_dir,
            std::slice::from_ref(&repo),
            anyhow::anyhow!("original launch failure"),
        );
        assert_eq!(format!("{error:#}"), "original launch failure");
        assert!(!session_dir.exists());
        assert_eq!(registered_worktrees(&repo.source), 1);
    }

    #[test]
    fn out_of_root_rollback_preserves_storage_and_target() {
        let temp = tempdir().unwrap();
        let app = test_app(temp.path());
        let (mut repo, session_dir) = isolated_unpublished_repo(&app, temp.path(), "escape");
        let outside = temp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("keep"), "keep\n").unwrap();
        // Lexically under sessions, but escapes it through `..`.
        repo.worktree = app.paths.sessions.join("../../outside");
        let error = app.rollback_failed_launch(
            &session_dir,
            &[repo],
            anyhow::anyhow!("original launch failure"),
        );
        assert!(format!("{error:#}").contains("outside Jbox session storage"));
        assert!(outside.join("keep").exists());
        assert!(session_dir.exists());
    }

    #[test]
    fn preserved_launch_keeps_original_error_and_recovery_guidance() {
        let temp = tempdir().unwrap();
        let app = test_app(temp.path());
        let session_dir = app.paths.sessions.join("ambiguous");
        std::fs::create_dir_all(&session_dir).unwrap();
        let error = app.preserve_failed_launch(
            &session_dir,
            "jbox-ambiguous",
            "guest absence could not be confirmed",
            anyhow::anyhow!("docker run timed out"),
        );
        let message = format!("{error:#}");
        assert!(message.contains("docker run timed out"), "{message}");
        assert!(message.contains("docker rm -f jbox-ambiguous"), "{message}");
        assert!(session_dir.exists());
    }

    #[test]
    fn container_spec_forwards_beads_budget_and_counts_only_portable_snapshots() {
        let temp = tempdir().unwrap();
        let app = test_app(temp.path());
        let mut first = test_session("budget", temp.path().join("first"))
            .repos
            .remove(0);
        let mut second = first.clone();
        second.name = "second".into();
        second.worktree = temp.path().join("second-worktree");
        second.mount = "/workspace/second".into();
        let mut absent = first.clone();
        absent.name = "absent".into();
        absent.worktree = temp.path().join("absent-worktree");
        absent.mount = "/workspace/absent".into();
        first.worktree = temp.path().join("first-worktree");
        let repos = [first, second, absent];
        for repo in &repos[..2] {
            std::fs::create_dir_all(repo.worktree.join(".beads")).unwrap();
            std::fs::write(repo.worktree.join(".beads/issues.jsonl"), "{}\n").unwrap();
        }
        assert_eq!(beads_workspace_count(&repos), 2);
        let ssh = temp.path().join("session/ssh");
        std::fs::create_dir_all(&ssh).unwrap();
        for policy in [
            "",
            "[beads]\nbootstrap_timeout_seconds=600\nprefix='legacy'\n",
        ] {
            let config = Config::from_toml(&format!(
                "version=1\n[jcode]\npersistent_credentials=false\n[git]\nnetwork=false\ncredentials='none'\n{policy}"
            ))
            .unwrap();
            let spec = app
                .container_spec(
                    &config,
                    &repos,
                    "jbox-budget",
                    &ssh,
                    SessionLaunch {
                        image: "test-image".into(),
                        ssh_host: "127.0.0.2".into(),
                    },
                )
                .unwrap();
            let env = spec
                .environment
                .iter()
                .cloned()
                .collect::<std::collections::HashMap<_, _>>();
            assert_eq!(env["JBOX_BEADS_WORKSPACE_COUNT"], "2");
            assert_eq!(
                env["JBOX_BEADS_BOOTSTRAP_TIMEOUT_SECONDS"],
                config.beads.bootstrap_timeout_seconds.to_string()
            );
            assert_eq!(env["JBOX_BEADS_WORKSPACE_0"], "/workspace/repo");
            assert_eq!(env["JBOX_BEADS_WORKSPACE_1"], "/workspace/second");
            assert_eq!(
                env["JBOX_BEADS_PREFIX_0"],
                config.beads.prefix.as_deref().unwrap_or(&repos[0].name)
            );
            assert_eq!(env["JBOX_BEADS_PREFIX_1"], "second");
            assert!(!env.contains_key("JBOX_BEADS_WORKSPACE_2"));

            std::fs::remove_file(repos[0].worktree.join(".beads/issues.jsonl")).unwrap();
            let spec = app
                .container_spec(
                    &config,
                    &repos,
                    "jbox-budget",
                    &ssh,
                    SessionLaunch {
                        image: "test-image".into(),
                        ssh_host: "127.0.0.2".into(),
                    },
                )
                .unwrap();
            let env = spec
                .environment
                .into_iter()
                .collect::<std::collections::HashMap<_, _>>();
            assert_eq!(env["JBOX_BEADS_PREFIX_0"], "second");
            std::fs::write(repos[0].worktree.join(".beads/issues.jsonl"), "{}\n").unwrap();
        }
    }

    #[test]
    fn managed_and_project_instructions_mount_only_in_guest_home() {
        let temp = tempdir().unwrap();
        assert!(
            Command::new("git")
                .args(["init", "-q"])
                .arg(temp.path())
                .status()
                .unwrap()
                .success()
        );
        std::fs::write(temp.path().join(".jbox.toml"), "version=1\n[git]\ncredentials='none'\n[jcode.agent.jbox]\ninstructions='Managed routing'\n[jcode.agent.project]\ninstructions='Project acceptance'\n").unwrap();
        let (config, _) = Config::load(temp.path()).unwrap();
        let ssh = temp.path().join("session/ssh");
        std::fs::create_dir_all(&ssh).unwrap();
        let spec = test_app(temp.path())
            .container_spec(
                &config,
                &[],
                "jbox-test",
                &ssh,
                SessionLaunch {
                    image: "test-image".into(),
                    ssh_host: "127.0.0.2".into(),
                },
            )
            .unwrap();
        let (source, _, writable) = spec
            .mounts
            .iter()
            .find(|(_, target, _)| target == Path::new("/home/jbox/AGENTS.md"))
            .unwrap();
        assert!(!writable);
        assert_eq!(
            std::fs::read_to_string(source).unwrap(),
            config.jcode.agent.render_instructions().unwrap()
        );
        assert!(!temp.path().join("AGENTS.md").exists());
        assert!(source.starts_with(temp.path().join("session/runtime")));
    }

    #[test]
    fn init_creates_a_config_and_tooling_image_without_overwriting() {
        let temp = tempdir().unwrap();
        assert!(
            Command::new("git")
                .args(["init", temp.path().to_str().unwrap()])
                .status()
                .unwrap()
                .success()
        );
        let app = test_app(temp.path());
        app.init(temp.path(), &["ripgrep".into(), "jq".into()])
            .unwrap();

        assert!(temp.path().join(".jbox.toml").is_file());
        let (config, _) = Config::load(temp.path()).unwrap();
        assert_eq!(config.jcode.default_provider.as_deref(), Some("claude"));
        assert_eq!(
            config.jcode.default_model.as_deref(),
            Some("claude-opus-5-5")
        );
        assert!(config.jcode.openai_reasoning_effort.is_none());
        assert!(config.jcode.openai_service_tier.is_none());
        let guest_config: toml::Table = guest_jcode_config(&config.jcode).parse().unwrap();
        assert_eq!(
            guest_config["provider"]["default_provider"].as_str(),
            Some("claude")
        );
        assert_eq!(
            guest_config["provider"]["default_model"].as_str(),
            Some("claude-opus-5-5")
        );
        assert_eq!(config.jcode.skills.len(), 1);
        assert_eq!(config.jcode.skills[0].repository, "bwbioinfo/skills");
        assert_eq!(config.jcode.skills[0].skill, None);
        assert!(
            config
                .jcode
                .agent
                .jbox
                .instructions
                .as_deref()
                .is_some_and(|instructions| instructions.contains("directly copy-pasteable"))
        );
        let dockerfile = std::fs::read_to_string(temp.path().join(".jbox/Dockerfile")).unwrap();
        assert!(dockerfile.contains("FROM ${JBOX_BASE_IMAGE}"));
        assert!(dockerfile.contains("    ripgrep \\"));
        assert!(dockerfile.contains("    jq \\"));
        app.init(temp.path(), &[]).unwrap();
    }

    #[test]
    fn init_rejects_unsafe_package_names_before_writing_files() {
        let temp = tempdir().unwrap();
        assert!(
            Command::new("git")
                .args(["init", temp.path().to_str().unwrap()])
                .status()
                .unwrap()
                .success()
        );
        let app = test_app(temp.path());
        assert!(app.init(temp.path(), &["jq;whoami".into()]).is_err());
        assert!(!temp.path().join(".jbox.toml").exists());
        assert!(!temp.path().join(".jbox/Dockerfile").exists());
    }

    #[test]
    fn init_uses_an_existing_dockerfile_without_replacing_it() {
        let temp = tempdir().unwrap();
        assert!(
            Command::new("git")
                .args(["init", temp.path().to_str().unwrap()])
                .status()
                .unwrap()
                .success()
        );
        let dockerfile = temp.path().join(".jbox/Dockerfile");
        std::fs::create_dir_all(dockerfile.parent().unwrap()).unwrap();
        std::fs::write(&dockerfile, "FROM debian:bookworm-slim\n").unwrap();

        test_app(temp.path()).init(temp.path(), &[]).unwrap();
        assert_eq!(
            std::fs::read_to_string(dockerfile).unwrap(),
            "FROM debian:bookworm-slim\n"
        );
    }

    #[test]
    fn init_creates_a_missing_dockerfile_beside_existing_config() {
        let temp = tempdir().unwrap();
        assert!(
            Command::new("git")
                .args(["init", temp.path().to_str().unwrap()])
                .status()
                .unwrap()
                .success()
        );
        let config = temp.path().join(".jbox.toml");
        let original_config = "version = 1\n[workspace]\nmount = \"/workspace/custom\"\n";
        std::fs::write(&config, original_config).unwrap();

        test_app(temp.path())
            .init(temp.path(), &["ripgrep".into()])
            .unwrap();

        let updated_config = std::fs::read_to_string(&config).unwrap();
        assert!(updated_config.starts_with(original_config));
        assert!(updated_config.contains("[image]\ndockerfile = \".jbox/Dockerfile\""));
        assert_eq!(
            Config::load(temp.path())
                .unwrap()
                .0
                .image
                .dockerfile
                .as_deref(),
            Some(".jbox/Dockerfile")
        );
        let dockerfile = std::fs::read_to_string(temp.path().join(".jbox/Dockerfile")).unwrap();
        assert!(dockerfile.contains("FROM ${JBOX_BASE_IMAGE}"));
        assert!(dockerfile.contains("ripgrep"));
    }

    #[test]
    fn host_staged_skills_mount_without_guest_fetch_or_github_credentials() {
        let temp = tempdir().unwrap();
        assert!(
            Command::new("git")
                .args(["init", temp.path().to_str().unwrap()])
                .status()
                .unwrap()
                .success()
        );
        std::fs::write(
            temp.path().join(".jbox.toml"),
            "version = 1\n[git]\ncredentials = 'none'\n[[jcode.skills]]\nrepository = 'example/skills'\n[[jcode.skills]]\nrepository = 'K-Dense-AI/scientific-agent-skills'\nskill = 'scanpy'\n",
        )
        .unwrap();
        let (config, _) = Config::load(temp.path()).unwrap();
        let ssh = temp.path().join("session/ssh");
        std::fs::create_dir_all(&ssh).unwrap();
        let agents = temp.path().join("session/runtime/agents");
        let missing = test_app(temp.path())
            .container_spec(
                &config,
                &[],
                "jbox-test",
                &ssh,
                SessionLaunch {
                    image: "test-image".into(),
                    ssh_host: "127.0.0.2".into(),
                },
            )
            .err()
            .unwrap();
        assert!(missing.to_string().contains("session skills are missing"));
        assert!(
            !agents.exists(),
            "mount construction must not silently stage skills"
        );
        let skill = agents.join("skills/example/SKILL.md");
        std::fs::create_dir_all(skill.parent().unwrap()).unwrap();
        std::fs::write(&skill, "---\nname: example\n---\nExample skill\n").unwrap();
        let spec = test_app(temp.path())
            .container_spec(
                &config,
                &[],
                "jbox-test",
                &ssh,
                SessionLaunch {
                    image: "test-image".into(),
                    ssh_host: "127.0.0.2".into(),
                },
            )
            .unwrap();

        assert!(
            spec.mounts
                .contains(&(agents.clone(), PathBuf::from("/home/jbox/.agents"), true,))
        );
        assert!(
            !spec
                .mounts
                .iter()
                .any(|(_, target, _)| { target == Path::new("/home/jbox/.config/gh/hosts.yml") })
        );
        assert!(!spec.environment.iter().any(|(name, _)| {
            name.starts_with("JBOX_SKILL_") || name.starts_with("JBOX_GITHUB_CLI_")
        }));

        let resumed = test_app(temp.path())
            .container_spec(
                &config,
                &[],
                "jbox-test",
                &ssh,
                SessionLaunch {
                    image: "test-image".into(),
                    ssh_host: "127.0.0.2".into(),
                },
            )
            .unwrap();
        assert!(
            resumed
                .mounts
                .contains(&(agents, PathBuf::from("/home/jbox/.agents"), true,))
        );
        assert!(
            !resumed
                .environment
                .iter()
                .any(|(name, _)| name.starts_with("JBOX_SKILL_"))
        );
        assert_eq!(
            std::fs::read_to_string(&skill).unwrap(),
            "---\nname: example\n---\nExample skill\n"
        );
    }

    #[test]
    fn scoped_github_profile_mounts_only_the_authorized_managed_account() {
        let temp = tempdir().unwrap();
        assert!(
            Command::new("git")
                .args(["init", temp.path().to_str().unwrap()])
                .status()
                .unwrap()
                .success()
        );
        std::fs::write(
            temp.path().join(".jbox.toml"),
            r#"version = 1
[git]
credentials = "none"

[[git.credential_profiles]]
name = "skills-reader"
account = "jbox-skills-bot"
expected_contents = "read"

[[git.repository_grants]]
id = "skills-fetch"
repository = "bwbioinfo/skills"
credential_profile = "skills-reader"
delivery = "guest-passthrough"
git = "read"
allowed_operations = ["clone"]
"#,
        )
        .unwrap();
        let (config, _) = Config::load(temp.path()).unwrap();
        let app = test_app(temp.path());
        let profile = app.paths.credentials.join("github/jbox-skills-bot.yml");
        std::fs::create_dir_all(profile.parent().unwrap()).unwrap();
        std::fs::write(
            &profile,
            "github.com:\n    user: \"jbox-skills-bot\"\n    oauth_token: \"test-token\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&profile, std::fs::Permissions::from_mode(0o600)).unwrap();
        let ssh = temp.path().join("session/ssh");
        std::fs::create_dir_all(&ssh).unwrap();

        let spec = app
            .container_spec(
                &config,
                &[],
                "jbox-test",
                &ssh,
                SessionLaunch {
                    image: "test-image".into(),
                    ssh_host: "127.0.0.2".into(),
                },
            )
            .unwrap();
        assert!(spec.mounts.contains(&(
            profile,
            PathBuf::from("/home/jbox/.config/gh/hosts.yml"),
            false,
        )));
        assert!(
            spec.environment
                .contains(&("JBOX_GITHUB_CLI_CREDENTIALS".into(), "scoped".into(),))
        );
        assert!(
            spec.environment
                .contains(&("JBOX_GITHUB_CLI_ACCOUNT".into(), "jbox-skills-bot".into(),))
        );
    }

    #[test]
    fn new_session_provisions_only_the_configured_guest_profile() {
        let temp = tempdir().unwrap();
        assert!(
            Command::new("git")
                .args(["init", temp.path().to_str().unwrap()])
                .status()
                .unwrap()
                .success()
        );
        std::fs::write(
            temp.path().join(".jbox.toml"),
            r#"version = 1
[git]
credentials = "none"

[[git.credential_profiles]]
name = "skills-reader"
account = "jbox-skills-bot"
expected_contents = "read"

[[git.repository_grants]]
id = "skills-fetch"
repository = "bwbioinfo/skills"
credential_profile = "skills-reader"
delivery = "guest-passthrough"
git = "read"
allowed_operations = ["clone"]
"#,
        )
        .unwrap();
        let (config, _) = Config::load(temp.path()).unwrap();
        let app = test_app(temp.path());
        let profile = app.paths.credentials.join("github/jbox-skills-bot.yml");
        std::fs::create_dir_all(profile.parent().unwrap()).unwrap();
        std::fs::write(
            &profile,
            "github.com:\n    user: \"jbox-skills-bot\"\n    oauth_token: \"test-token\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&profile, std::fs::Permissions::from_mode(0o600)).unwrap();

        let report = app
            .ensure_configured_guest_github_profile(&config)
            .unwrap()
            .unwrap();
        assert_eq!(report.account, "jbox-skills-bot");
        assert_eq!(report.source, report.destination);

        let mut brokered_only = config.clone();
        brokered_only.git.repository_grants[0].delivery = GitCredentialDelivery::Brokered;
        assert!(
            app.ensure_configured_guest_github_profile(&brokered_only)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn attach_arguments_do_not_override_remote_server_configuration() {
        assert_eq!(
            jcode_attach_args("127.0.0.2", "/workspace/project", None),
            vec![
                "--no-update",
                "--ssh",
                "jbox@127.0.0.2",
                "--ssh-binary",
                "/usr/local/bin/jcode",
                "--ssh-server-socket",
                JCODE_SOCKET,
                "--remote-working-dir",
                "/workspace/project",
            ]
        );
    }

    #[test]
    fn attach_arguments_never_supply_local_selection_overrides() {
        let args = jcode_attach_args("127.0.0.2", "/workspace/project", None);

        assert!(!args.iter().any(|arg| arg == "--provider"));
        assert!(!args.iter().any(|arg| arg == "--model"));
    }

    #[test]
    fn attach_arguments_resume_a_recorded_remote_session() {
        let args = jcode_attach_args("127.0.0.2", "/workspace/project", Some("session_fox_123"));

        assert!(args.ends_with(&["--resume".into(), "session_fox_123".into()]));
    }

    #[test]
    fn jcode_continuity_is_scoped_to_each_repository_mount() {
        let temp = tempdir().unwrap();
        let app = test_app(temp.path());
        let mut session = test_session("project-session", temp.path().join("primary"));
        session.repos.push(RepoState {
            name: "sibling".into(),
            source: temp.path().join("sibling"),
            worktree: temp.path().join("sibling-worktree"),
            mount: "/workspace/sibling".into(),
            branch: "jbox/project-session/sibling".into(),
            base_commit: "deadbeef".into(),
            host_gitfile: temp.path().join("sibling-gitfile"),
            beads_snapshot: None,
            beads_bootstrap: Vec::new(),
        });

        app.paths
            .save_last_jcode_session_id(&session.id, &session.repos[0].mount, "session_primary_123")
            .unwrap();
        app.paths
            .save_last_jcode_session_id(&session.id, &session.repos[1].mount, "session_sibling_456")
            .unwrap();

        assert_eq!(
            app.repository_jcode_session_id(&session, &session.repos[0].mount),
            Some("session_primary_123".into())
        );
        assert_eq!(
            app.repository_jcode_session_id(&session, &session.repos[1].mount),
            Some("session_sibling_456".into())
        );
    }

    #[test]
    fn multi_repository_sessions_do_not_resume_a_legacy_shared_conversation() {
        let temp = tempdir().unwrap();
        let app = test_app(temp.path());
        let mut session = test_session("project-session", temp.path().join("primary"));
        session.repos.push(RepoState {
            name: "sibling".into(),
            source: temp.path().join("sibling"),
            worktree: temp.path().join("sibling-worktree"),
            mount: "/workspace/sibling".into(),
            branch: "jbox/project-session/sibling".into(),
            base_commit: "deadbeef".into(),
            host_gitfile: temp.path().join("sibling-gitfile"),
            beads_snapshot: None,
            beads_bootstrap: Vec::new(),
        });
        let legacy_marker = app
            .paths
            .sessions
            .join(&session.id)
            .join("runtime/jcode/last-session-id");
        std::fs::create_dir_all(legacy_marker.parent().unwrap()).unwrap();
        std::fs::write(&legacy_marker, "session_legacy_789\n").unwrap();

        assert_eq!(
            app.repository_jcode_session_id(&session, &session.repos[1].mount),
            None
        );

        session.repos.truncate(1);
        assert_eq!(
            app.repository_jcode_session_id(&session, &session.repos[0].mount),
            Some("session_legacy_789".into())
        );
    }

    #[test]
    fn multi_repository_attachments_require_the_scoped_hook_after_upgrade() {
        let temp = tempdir().unwrap();
        let app = test_app(temp.path());
        let mut session = test_session("project-session", temp.path().join("primary"));
        session.repos.push(RepoState {
            name: "sibling".into(),
            source: temp.path().join("sibling"),
            worktree: temp.path().join("sibling-worktree"),
            mount: "/workspace/sibling".into(),
            branch: "jbox/project-session/sibling".into(),
            base_commit: "deadbeef".into(),
            host_gitfile: temp.path().join("sibling-gitfile"),
            beads_snapshot: None,
            beads_bootstrap: Vec::new(),
        });

        assert!(app.requires_repository_scoped_jcode_restart(&session));
        let marker = app
            .paths
            .sessions
            .join(&session.id)
            .join("runtime/jcode/repository-scoped-continuity-v1");
        std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
        std::fs::write(&marker, "v1\n").unwrap();
        assert!(!app.requires_repository_scoped_jcode_restart(&session));
    }

    #[test]
    fn session_start_hook_records_conversations_by_guest_mount() {
        let temp = tempdir().unwrap();
        let mut session = test_session("project-session", temp.path().join("primary"));
        session.repos.push(RepoState {
            name: "sibling".into(),
            source: temp.path().join("sibling"),
            worktree: temp.path().join("sibling-worktree"),
            mount: "/workspace/sibling".into(),
            branch: "jbox/project-session/sibling".into(),
            base_commit: "deadbeef".into(),
            host_gitfile: temp.path().join("sibling-gitfile"),
            beads_snapshot: None,
            beads_bootstrap: Vec::new(),
        });

        let hook = jcode_session_start_hook(&session.repos);
        for repo in &session.repos {
            assert!(hook.contains(&format!(
                "  {}) out=/home/jbox/.local/share/jcode/{} ;;",
                shell_single_quote(&repo.mount),
                JboxPaths::jcode_session_marker_name(&repo.mount),
            )));
        }
        assert!(!hook.contains("out=/home/jbox/.local/share/jcode/last-session-id\n"));
        assert_eq!(
            shell_single_quote("/workspace/it's-safe"),
            "'/workspace/it'\\''s-safe'"
        );

        let mut shell = Command::new("sh")
            .arg("-n")
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        shell
            .stdin
            .as_mut()
            .unwrap()
            .write_all(hook.as_bytes())
            .unwrap();
        assert!(shell.wait().unwrap().success());
    }

    #[test]
    fn explicit_attachment_prefers_the_current_project_repository_mount() {
        let temp = tempdir().unwrap();
        let primary = temp.path().join("primary");
        let sibling = temp.path().join("sibling");
        let sibling_nested = sibling.join("nested");
        std::fs::create_dir_all(&primary).unwrap();
        std::fs::create_dir_all(&sibling_nested).unwrap();
        git(&primary, &["init"]);
        git(&sibling, &["init"]);

        let mut session = test_session("project-session", primary.clone());
        session.repos.push(RepoState {
            name: "sibling".into(),
            source: sibling.clone(),
            worktree: temp.path().join("sibling-worktree"),
            mount: "/workspace/sibling".into(),
            branch: "jbox/project-session/sibling".into(),
            base_commit: "deadbeef".into(),
            host_gitfile: temp.path().join("sibling-gitfile"),
            beads_snapshot: None,
            beads_bootstrap: Vec::new(),
        });

        assert_eq!(
            attachment_mount(&session, &sibling_nested),
            "/workspace/sibling"
        );
        assert_eq!(attachment_mount(&session, temp.path()), "/workspace/repo");
    }

    #[test]
    fn jbox_terminal_identity_is_distinct_and_control_safe() {
        let session = terminal_label("calm-fox\u{1b}]2;not-a-title\u{7}");
        let mount = terminal_label("/workspace/project\nnext");

        assert_eq!(session, "calm-fox]2;not-a-title");
        assert_eq!(mount, "/workspace/projectnext");
        assert_eq!(
            jbox_terminal_title(&session, &mount),
            "[📦 JBOX] calm-fox]2;not-a-title · /workspace/projectnext"
        );
    }

    #[test]
    fn transport_only_override_is_mounted_into_guest() {
        let temp = tempdir().unwrap();
        let ssh = temp.path().join("session/ssh");
        std::fs::create_dir_all(&ssh).unwrap();
        for transport in ["auto", "https", "websocket"] {
            let config = Config::from_toml(&format!(
                "version = 1\n[jcode]\nopenai_transport = '{transport}'\n"
            ))
            .unwrap();
            let spec = test_app(temp.path())
                .container_spec(
                    &config,
                    &[],
                    "jbox-test",
                    &ssh,
                    SessionLaunch {
                        image: "test-image".into(),
                        ssh_host: "127.0.0.2".into(),
                    },
                )
                .unwrap();
            let (source, _, _) = spec
                .mounts
                .iter()
                .find(|(_, target, _)| target == Path::new("/home/jbox/.jcode/config.toml"))
                .expect("transport-only settings must reach the guest daemon");
            let parsed: toml::Value =
                toml::from_str(&std::fs::read_to_string(source).unwrap()).unwrap();
            assert_eq!(
                parsed["provider"]["openai_transport"].as_str(),
                Some(transport)
            );
        }
    }

    #[test]
    fn guest_jcode_config_applies_project_preference_overrides() {
        let config = config::Jcode {
            persistent_credentials: true,
            skills: Vec::new(),
            agent: config::Agent::default(),
            default_provider: Some("openai".into()),
            default_model: Some("gpt-5.6-terra".into()),
            openai_reasoning_effort: Some("high".into()),
            openai_service_tier: Some("off".into()),
            openai_transport: Some("https".into()),
        };

        let rendered = guest_jcode_config(&config);
        let parsed: toml::Value = toml::from_str(&rendered).unwrap();
        assert_eq!(
            parsed["provider"]["openai_transport"].as_str(),
            Some("https")
        );
        assert_eq!(
            parsed["provider"]["default_model"].as_str(),
            Some("gpt-5.6-terra")
        );
        assert_eq!(
            parsed["provider"]["openai_reasoning_effort"].as_str(),
            Some("high")
        );
        assert_eq!(
            parsed["provider"]["openai_service_tier"].as_str(),
            Some("off")
        );
    }
}
