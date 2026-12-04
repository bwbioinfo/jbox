# jbox

`jbox` creates disposable Kata microVM workspaces for [jcode](https://github.com/1jehuang/jcode). It uses session-specific Git worktrees as the only code persistence layer, never bind-mounting the launching checkout into the guest.

> **MVP status:** the Git isolation, state, Docker/Kata lifecycle, jcode SSH bridge, dedicated credentials, multi-repository config, inspection, safe cleanup, and TTL watcher are implemented. The target Arch/Manjaro host was validated with Kata 4 runtime-rs and Docker.

## Versioning

Jbox uses semantic versions in the form `a.b.c`. Additive features increment
the middle component, for example `0.2.0` to `0.3.0`. Compatible fixes and
documentation-only releases increment `c`, while breaking compatibility changes
increment `a`.

## Contributing

The repository pins its Rust toolchain and quality components in
[`rust-toolchain.toml`](rust-toolchain.toml). See the
[contributor development guide](CLAUDE.md#build--test) for the required local
formatting, Clippy, test, and CLI checks before submitting changes.

## Implementation plan and result

1. Resolve a versioned project config, canonicalize every path, and create a branch/worktree for every participating repository.
2. Build or reuse a local OCI image with jcode and SSH baked in.
3. Run that image under Kata, exposing only generated worktrees and explicit approved mounts.
4. Connect the local jcode TUI to the guest daemon through an ephemeral SSH key.
5. Persist only dedicated jbox credentials and Git worktrees. Stop expired VMs without discarding changes.

The shipped Rust implementation follows this plan. It has narrow `Engine` and `ContainerSpec` contracts, keeping the Kata runtime separate from CLI, config, Git, image, state, credentials, and path validation layers.

## Why Docker + Kata for this MVP

The initial preference was Podman + Kata. Current Arch-based Kata deployment is rootful, however, while Podman's strongest host-isolation networking configuration is rootless. This makes the combination unsuitable as the default secure path on this target. Docker is installed on this host and its Kata runtime registration is a direct, supported OCI-runtime integration, so this MVP selects **Docker + Kata** behind the engine abstraction.

Host investigation found hardware virtualization available (`/dev/kvm`, Intel VT-x, and `kvm_intel`). The current AUR package is [`kata-all-bin`](https://aur.archlinux.org/packages/kata-all-bin). Kata's [quick start](https://kata-containers.github.io/kata-containers/quick-start-guide/) and [installation guide](https://kata-containers.github.io/kata-containers/installation/) describe the runtime model. Kata 4.x defaults to the `runtime-rs` shim, while the older Go `kata-runtime` remains available but deprecated.

### Host setup for Arch/Manjaro

Install Kata yourself because package installation modifies the host and needs
administrator access. Then use `jbox prime` to load its guest-networking
modules for the current boot:

```bash
yay -S kata-all-bin
jbox prime
```

`jbox prime` explicitly invokes `sudo modprobe vhost_vsock` and `sudo modprobe
vhost_net`, verifies the result with `jbox doctor`, and never changes persistent
host configuration.
`/dev/kvm` and `/dev/vhost-vsock` must be available. Persist the loaded modules
after a successful smoke test with a root-owned
`/etc/modules-load.d/kata-containers.conf` containing `vhost_vsock` and
`vhost_net`.

When interactive session startup discovers either required module is missing,
jbox offers to run `jbox prime` before it creates a session. Non-interactive
invocations never invoke `sudo`; they fail with the command to run first.

`kata-all-bin` 4.x packages the supported `runtime-rs` shim at
`/opt/kata/runtime-rs/bin/containerd-shim-kata-v2`. Register that shim with Docker
using the packaged QEMU runtime-rs configuration. This complete command safely
updates the existing `/etc/docker/daemon.json`, preserving other valid JSON
settings and runtimes such as NVIDIA, then restarts and verifies Docker:

```bash
sudo python3 - <<'PY'
import json
from pathlib import Path

path = Path("/etc/docker/daemon.json")
path.parent.mkdir(parents=True, exist_ok=True)
config = {} if not path.exists() else json.loads(path.read_text())
runtimes = config.setdefault("runtimes", {})
runtimes["kata"] = {
    "runtimeType": "/opt/kata/runtime-rs/bin/containerd-shim-kata-v2",
    "options": {
        "ConfigPath": "/opt/kata/share/defaults/kata-containers/runtime-rs/configuration-qemu-runtime-rs.toml"
    },
}
path.write_text(json.dumps(config, indent=2) + "\n")
PY
sudo systemctl restart docker
docker info --format '{{json .Runtimes}}'
docker run --runtime kata --rm alpine:latest uname -r
jbox doctor
```

The `ConfigPath` avoids needing a system-wide copy. If a local override is required,
the correct source for this package is
`/opt/kata/share/defaults/kata-containers/runtime-rs/configuration-qemu-runtime-rs.toml`,
not the absent legacy `configuration-qemu.toml`. `jbox doctor` refuses to launch
unless Docker reports a runtime named `kata`.

## Use

Install Jbox from its source checkout:

```bash
cargo install --path .
```

Then, from the root of the Git repository you want to isolate, run:

```bash
jbox init
jbox .
```

`jbox init` creates a `.jbox.toml` for the current Git repository and, when it
does not already exist, a `.jbox/Dockerfile` that extends jbox's runtime image.
Ordinary initialization never overwrites either file. Pass `--tool` repeatedly to install Debian
packages in the generated image, for example `jbox init --tool tree --tool
wget`. For any other customization, edit the generated Dockerfile and add normal
Dockerfile instructions. Its content is hashed, so the next `jbox .` rebuilds
the project image automatically when it changes.

### Default guest tooling

The default image is a Debian Bookworm-based **development environment**, not
just the Jcode runtime. No `--tool` arguments are needed for:

| Area | Included tools |
| --- | --- |
| Rust | Rust 1.100.1, Cargo, rustup, rustfmt, Clippy, rust-analyzer |
| Native builds | GCC/G++, Make (`build-essential`), CMake, Ninja, pkg-config, OpenSSL development headers |
| Python | Python 3.15.2, pip 26.2.2, venv, development headers, uv/uvx 0.13.9 |
| JavaScript | Node.js 26.13.1 (LTS), npm/npx 12.2.3, pnpm/pnpx 12.21.0 |
| Frontend | TypeScript 7.0.2 (`tsc`), Vite 8.3.8, ESLint 10.15.0, React and React DOM 19.3.1, Playwright Test 1.65.1 with Chromium, Firefox and WebKit |
| GPU diagnostics and builds | `lspci`, `clinfo`, `vulkaninfo`, `glslangValidator`, Vulkan and OpenCL development headers/loaders, Mesa Vulkan drivers |
| CUDA development | CUDA 13.5 compiler (`nvcc`) and runtime development files, installed from NVIDIA's Debian repository |
| Shell and inspection | Bash, ripgrep (`rg`), jq, file, less, procps, ShellCheck |
| Data and transfers | sqlite3, rsync, rclone 1.76.0 |
| Git and connectivity | Git, GitHub CLI (`gh`) 2.105.0, OpenSSH client/server, curl, CA certificates |
| Archives | tar, gzip, xz, zip, unzip |
| Publishing | Quarto 1.11.9 with its bundled Pandoc and rendering resources |
| Creative automation | 18 ArtCraft headless CLIs, Fontconfig, DejaVu and Liberation fonts |
| Agent workflow | Jcode, Beads (`bd`) 1.3.4, guest-local Beads hydration and safe Git hook |

The [default tooling](docs/default-tools.md) was checked against upstream sources
on **November 18, 2026**. The selected versions are recorded in
`templates/base.Dockerfile` and the [ArtCraft manifest](templates/artcraft-releases.json).
They are not silently upgraded during guest startup. Updating a bundled Dockerfile, installer,
or ArtCraft release pin invalidates the base and dependent project image caches.
The local Jcode launcher and executable contents are also part of the cache key,
so a Jcode upgrade or rebuild selects a new base and dependent project image.
An upgraded Jbox builds the new image for fresh sessions. Existing running or
retained guests are unchanged. `jbox init --update` does not refresh images.
Project `rust-toolchain.toml` files can still select their own Rust toolchains.

Rust proxies remain available to non-interactive SSH commands, and Cargo's
cache lives in `/home/jbox/.cargo`. Startup creates a writable
`/home/jbox/.rustup` after the tmpfs home is mounted, linking the immutable baked
compiler without copying it into RAM. Additional project toolchains install
there without making the root filesystem writable. To customize targets or
components, install a separate user-local toolchain:

```bash
rustup toolchain install stable --profile minimal --component rustfmt --component clippy
rustup default stable
rustup target add wasm32-unknown-unknown --toolchain stable
```

Global npm installs use `/home/jbox/.local`; both user binary directories are
on the guest PATH. `PNPM_HOME=/home/jbox/.local/bin` is also set for Docker and SSH
sessions, keeping pnpm's global binaries writable and discoverable. uv uses its
normal user-local cache, tool directory, and `~/.local/bin` entry points. Use
project virtual environments for Python dependencies. uv and rclone binaries
come from version-pinned official images. pnpm is installed at its pinned
version in the Node build stage with explicit package-scoped approval for the
lifecycle scripts its native binary requires. npm/npx are explicitly pinned
within Node's existing npm 11 major line instead of adopting npm 12
automatically. sqlite3, rsync, ShellCheck and the native build tools use Debian
Bookworm packages from the configured repositories at image-build time,
including Debian's security backports. GitHub CLI uses its official
APT repository. Beads uses a version- and SHA-256-pinned official archive,
with release notes and license retained under `/opt/beads`, rather than a
floating shell installer. See [the default-tool review](docs/default-tools.md)
for upstream sources, update decisions and validation limits.

The frontend CLIs are available globally for convenience, and React and React
DOM are included in the global package store. **Global packages do not replace
project dependencies**: Node's normal module resolution, Vite builds, ESLint
plugins and Playwright tests use the application's own `node_modules`. Install
the dependencies in its `package.json` using its lockfile, for example `npm ci`
or `pnpm install --frozen-lockfile`. This also installs any other application
packages and project-specific plugins, rather than guessing them in the image.
The baked Playwright browsers are shared at `/opt/ms-playwright` for both Docker
and SSH sessions. They match Playwright 1.65.1; another project version can need
different browser revisions. For that project, use a writable cache and install
the matching browsers, for example:

```bash
export PLAYWRIGHT_BROWSERS_PATH="$HOME/.cache/ms-playwright"
npx playwright install
```

Keep that environment variable set when running the project's tests. Browser
downloads require network access, and a version with new system requirements
may need additional image customization. The browser cache and dependencies
increase image size; existing guests do not receive them automatically.

### GPU testing limits

The default image includes PCI, OpenCL and Vulkan discovery tools and headers,
plus a GLSL-to-SPIR-V compiler. Try `lspci`, `clinfo -l` and
`vulkaninfo --summary` to inspect what the guest can actually see. Mesa may
report a **software** Vulkan device such as llvmpipe, which is useful for
functional tests but is not evidence of GPU acceleration. OpenCL's loader and
headers do not include a vendor OpenCL implementation, so an empty device list
is expected in an unconfigured guest.

Jbox does **not** currently pass host GPUs to Kata guests. The CUDA compiler and
runtime development files can compile CUDA programs, but they do not install
`nvidia-smi`, NVIDIA drivers, the full CUDA library suite, or machine-learning
frameworks, and cannot run CUDA hardware tests on their own. The compiler meta-
package and `nvcc` are version-pinned; their dependencies are selected from
NVIDIA's signed Debian repository at image-build time. Real GPU use requires an
explicitly designed and configured Kata device-passthrough path, compatible guest kernel and drivers,
and host prerequisites. It can affect the host GPU and isolation boundary, so
Jbox does not configure or enable it automatically. See the
[GPU testing plan](docs/gpu-testing-plan.md) for the staged work, safety
constraints and current validation gaps. On the host, `jbox doctor` reports
read-only PCI, IOMMU group and VFIO observations. These do not prove that
passthrough is ready or that GPU access is enabled.

rclone's configuration stays guest-local unless you explicitly configure an
approved credential mechanism. No host rclone config, cloud credentials, FUSE
device, or additional container capabilities are imported or enabled. File
transfer commands are available, but `rclone mount` is not enabled by default.

Quarto uses the official Linux x86_64 tarball, pinned to 1.10.19 and SHA-256
verified before extraction under `/opt/quarto`. This release was checked on
**October 24, 2026**. The `quarto` command is on both Docker and SSH PATHs, and
image builds verify a plain Markdown-to-HTML render as the non-root guest user.
The complete upstream bundle is retained, including Pandoc and Deno. R/knitr,
Julia, Jupyter and project Python packages, TeX/TinyTeX, and a headless browser
are not installed by this addition. Install the engines and dependencies needed
by your project explicitly. Plain HTML rendering does not require them. No
publishing credentials or host Quarto configuration are imported.

ArtCraft commands are `photocraft-cli`, `vectorcraft-cli`, `filmcraft-cli`,
`lightcraft-cli`, `pdfcraft-cli`, `effectcraft-cli`, `designcraft-cli`,
`figcraft-cli`, `wordcraft-cli`, `soundcraft-cli`, `deckcraft-cli`, `cadcraft-cli`,
`gridcraft-cli`, `texturecraft-cli`, `craft-anything-cli`, and community-maintained
`solidcraft-cli`. These are official Linux x86_64 prebuilt releases, not GUI
applications or a desktop launcher. `templates/artcraft-releases.json` pins each
archive URL and SHA-256. The installer checks the checksum before safe extraction,
omits desktop executables, and preserves relative resources, OCR models, fonts,
and third-party notices under `/opt/artcraft`. Installed release metadata is
available at `/opt/artcraft/releases.json`. Each CLI must pass bounded startup
checks as the non-root guest user during the image build: `--version` and
`--help`, or `commands` for DeckCraft and CadCraft. PdfCraft must also discover
its two nonempty OCR models and report OCR available. See
[ArtCraft tooling](docs/artcraft.md) for the version matrix and update procedure.
GUI/GPU workflows and every creative export format are not implied by these
headless smoke checks.
The PDF OCR model files carry CC-BY-SA-4.0 notices distinct from the applications'
MIT/Apache-2.0 code and the fonts' OFL licenses; these notices are retained.
The verified headless ArtCraft payload is approximately **1,146 MiB before image
compression**, in addition to the language toolchains. See the
[2026-11-02 acceptance report](docs/artcraft-acceptance-2026-11-02.md) for real
artifact checks, workflow results and the remaining host-only Docker/Kata gate.
Initial builds require
network access to the official image/package/release sources, while installed
tools do not need to be downloaded again when a guest starts.

Useful project-specific additions include **clang/lld/gdb** for native debugging and
**FFmpeg/Poppler** for media and PDF interoperability. Keep browsers, document
publishing stacks, database servers, GPUs, and language-specific SDKs opt-in to
avoid increasing every session's image size and maintenance surface.

When changing the image or installer, run the repository's Rust quality gate
and the offline installer regressions:

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
cargo run -- --help
PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s tests -p 'test_*.py' -v
```

The installer tests need Python 3.11+. Extraction accepts only regular files and
directories, rejecting links, special files, and unsafe paths even on Python
versions without tar extraction filters. A real Docker/Kata build and fresh guest
session on the host remain necessary to verify image layers, runtime linkage,
SSH environment, and the image's built-in non-root smoke checks.

### Refresh managed defaults without reinitializing the project

After upgrading the installed Jbox binary, run this from your repository:

```bash
jbox init --update
```

An explicit repository path is also supported, including a nested directory.
`--update` requires an existing `.jbox.toml` and cannot be combined with
`--tool`. It uses **bundled defaults from the installed Jbox version**, not a
live model catalog or network download. Its scope is deliberately narrow:

- Refresh recognized rolling model versions within the selected family and
  provider: GPT Sol, Claude Sonnet/Opus, North Mini Code, and Qwen 27B.
  Provider, effort, service tier, and credential choices remain unchanged.
  Missing model settings stay inherited. Custom, newer, dated, and context-size
  variants stay untouched, as do upgrades incompatible with preserved effort
  (for example, Sol's unsupported `none` or `minimal` effort).
- Merge bundled default skill sources into a collection that opted in with
  `managed = true`. Existing custom sources, pins, selectors, private-source
  declarations, and hidden-directory settings are preserved. An existing source
  from the same repository blocks a broader default, so a pinned named skill
  cannot be bypassed by an unpinned whole-repository install. Missing skills and
  explicit `skills = []` stay untouched. `managed = false` explicitly opts out.
  Only an unmodified, unpinned legacy default source with no ownership flag can
  be adopted automatically, and duplicate matches are not guessed.
- Replace only `[jcode.agent.jbox].instructions` with the managed prompt from
  `templates/jbox-prompt.md`. Create an empty project authoring section if needed,
  but never replace `[jcode.agent.project]` or project `AGENTS.md` content.

Resources, runtime, image, workspace, repositories, mounts, network, Git policy,
and every other project setting remain unchanged. No Dockerfile, credential,
Jbox global state, or live session is initialized or modified. Skill installation
still happens inside a **fresh guest**, not during this command. Retained guests
and already imported skills are not refreshed by a configuration update.

The updater validates the complete candidate before an atomic replacement,
retains comments and value formatting where unchanged, preserves LF/CRLF and
final-newline style, and leaves an already-current file's bytes and modification
time alone. Symlinks, multiple hard links, and owner/group changes are refused.
Jbox updaters use an advisory repository lock and recheck the source for observed
concurrent changes. Run this in a trusted checkout and do not edit the config
concurrently in another program, which need not honor Jbox's lock.

Legacy `[jcode.agent].instructions` remains supported at runtime. Updates migrate
only exact known whole generated prompts. If you edited or mixed project text
into a legacy prompt, the command **refuses without changing files**. Manually
move project guidance into `[jcode.agent.project].instructions`, remove the
legacy `instructions` key, then rerun `jbox init --update` to supply the managed
Jbox prompt. The version-1 configuration format remains backward compatible.

Every jbox base image includes the Beads CLI (`bd` and its `beads` alias),
installed by the upstream checksum-verifying installer. Run `bd init` from a
guest worktree when the project should use Beads issue tracking.

The default Debian guest tooling also includes `rustfmt`, so Rust formatting
checks can run inside a newly built Jbox image. Existing running guests retain
their current image and toolchain until they are recreated.

The generated template installs every discoverable skill from
`bwbioinfo/skills`. Add other GitHub sources with `[[jcode.skills]]`. Jbox
fetches skills **on the host** with the host's authenticated `gh` before the
guest starts, then snapshots the resulting files, and only files, into the
session's `.agents` directory, where Jcode discovers them. The guest never runs
`gh skill install`. Every skill source needs `network.internet = true`.
`private = true` documents a source that needs host `gh` authentication. It does
not require guest Git network access, `git.credentials`, or a guest-passthrough
grant. A configured `pin` is honored by the host fetch.

Keyring-backed host logins work because the fetch runs through the host `gh`.
Skill fetching never exports a token into Docker build arguments, image layers,
or guest mounts. Only the installed skill files and their source metadata are
retained in the session.

If a fetch fails (for example the host `gh` is not authenticated or cannot read
the repository, or a pin does not exist), the session fails before launch.
Resuming a session reuses its existing snapshot and does not refetch. Guest Git
credentials remain a separate opt-in through `[git]` for guest Git work.

```toml
[[jcode.skills]]
# Omit `skill` to install all discovered skills from this private repository.
repository = "bwbioinfo/skills"
private = true
managed = true # Opt into default-source merging, while keeping explicit pins/settings.

[[jcode.skills]]
repository = "K-Dense-AI/scientific-agent-skills"
skill = "scanpy"
# pin = "v1.2.3"
# allow_hidden_dirs = true
# private = false
```

Skill snapshots are session-scoped. They never modify the host checkout or
host credentials. Provider and model selection is inherited from the local host
Jcode client when omitted. Project settings can override this in a
session-scoped guest Jcode configuration. The generated template selects the
Claude subscription route (`claude`) with Claude Opus 5.5 (`claude-opus-5-5`).
The guest still needs usable Claude OAuth credentials and allowance. This
setting does not implement automatic provider fallback.

### Managed Jbox prompt and project instructions

New configurations separate the managed `[jcode.agent.jbox]` prompt from
project-owned `[jcode.agent.project]` guidance. Jbox supplies the managed prompt
from `templates/jbox-prompt.md`, shared by initialization and updates. Its model
routing policy uses Opus 5.5 as the lead session's daily driver, with Sonnet 5.5
for bounded implementation and Haiku 5.5 for lightweight, verifiable delegated
work. Use Opus for difficult delegated work, and use authorized fallback routes
only when appropriate. The `jcode-jbox` skill covers model selection and delegation.

The managed prompt prominently reminds agents that a project can span multiple
repositories. Agents must identify the primary workspace and additional
`[[repos]]` guest mounts, follow each affected repository's local instructions,
and track changes, validation, and commits per repository. Cross-repository
dependencies require coordinated checks, and completion reports must cover every
affected repository rather than just the starting checkout. Repository grants
and mount boundaries still apply independently.

The layout comes from the primary repository's `.jbox.toml`. `[workspace].mount`
locates its editable guest worktree, normally `/workspace/project`. Each
`[[repos]]` entry maps a host repository `path` to a separate absolute guest
`mount`, commonly a sibling such as `/workspace/api` or
`/workspace/infrastructure`. Relative host paths resolve from the primary
repository root, not the guest's current directory. These worktrees are separate
Git roots, not automatically submodules, and their common parent is not a Git
repository. Guest mount paths are configurable except `/home/jbox` and its
ancestors, which are reserved for the runtime's private home tmpfs. This
repository's checked-in configuration uses `/workspace/jbox` for Jbox and
`/workspace/skills` for the separate skills repository.

Extra `[[mounts]]` entries map host `source` paths to guest `target` paths and
default to `writable = false`. They supply data, not additional editable Git
worktrees. **Mounted reference/input data is immutable**, even when technically
writable: agents must not edit, delete, rename, change permissions, or write
indexes, sidecars, caches, lockfiles, journals, or outputs into it. Outputs and
tool state belong in an approved writable workspace, scratch directory, or
output mount. Tools requiring adjacent writes must use an approved writable copy
or stop for guidance, never bypass mount protections. Changing reference data
requires explicit approval through the host workflow, not a guest workaround.

Put repository-specific commands, acceptance criteria, and scientific constraints
in the project section, not the managed prompt. This is a complete minimal
`.jbox.toml` example. In an initialized project, add only its project section
without replacing the other settings:

```toml
version = 1

[jcode.agent.project]
instructions = """
Use the repository's documented build and test commands.
Run the scientific acceptance workflow before declaring results complete.
Preserve project-specific data and deployment settings.
"""
```

Run `jbox init --update` to supply the managed prompt for this minimal file.
Jbox renders managed guidance, any retained legacy instructions, and then project
guidance in separate sections of the guest's global `~/AGENTS.md`. Jcode loads
this after the repository's `AGENTS.md`; neither file in the worktree is changed.
Each populated prompt allows 64 KiB, with a combined rendered limit of 128 KiB.
An empty project placeholder is allowed. These instructions apply to fresh
sessions, not existing running guests.

```toml
[jcode]
default_provider = "claude"
default_model = "claude-opus-5-5"
```

Remove any of these keys to inherit that individual value from the host Jcode
client. The generated guest `config.toml` is session-scoped and contains no
credentials. `jbox init --update` does not change an existing project's provider.
To migrate an existing project, set both keys above in its `.jbox.toml` and
start a fresh session. OpenAI-specific settings are not needed for Claude.

`jbox .` creates a session on first use, prints each worktree branch and base
commit, starts the guest, and opens the local jcode TUI. On subsequent launches
from the same original Git repository (including its subdirectories), it
reconnects to the most recently active retained jbox session instead of creating
another one. A running guest is attached directly; a stopped guest is restarted
from its retained worktree, then attached. Jbox resumes the Jcode conversation
recorded for that repository mount, not a sibling repository in the same VM.
Jcode's saved conversation survives a guest restart when
`jcode.persistent_credentials = true` (the default). If no conversation has
been recorded yet, Jcode starts a new one. With persistence disabled, a
stopped guest retains its worktrees but starts a new Jcode conversation on
restart because its previous Jcode home was ephemeral. The VM remains
alive after the TUI disconnects. Use `jbox --new .` (or `jbox run --new PATH`)
to create a separate fresh workspace. `--include-host-changes` requires `--new`
so it cannot be silently ignored during reconnection. `--no-attach` reuses or
restarts the guest without opening Jcode. Cleaning a session removes its
worktree and continuity marker, so it is not eligible for automatic reconnection.
On a cold guest, Jbox reports SSH readiness progress while the guest prepares its
workspaces. If the guest exits before SSH starts, startup fails rather than
waiting for the full readiness deadline. A Docker command that stops responding
also fails with an explicit timeout instead of leaving reconnection silent.
Newly built guest images allow **180 seconds per Beads workspace** for the full
bootstrap, including import, export, integrity checks, and hook setup. Override
this in the primary repository's `.jbox.toml` when a large database needs more
time:

```toml
[beads]
bootstrap_timeout_seconds = 600
```

The value must be an integer from 1 to 3600 seconds. Zero does not disable the
deadline. Startup remains fail-closed: SSH starts only after every workspace
passes its checks. Logs identify workspace, active phase, elapsed time, and exit
status. Host SSH readiness automatically allows 60 seconds of headroom plus
`(bootstrap_timeout_seconds + 5) * Beads_workspace_count`; it no longer truncates
multi-repository hydration at a fixed 300-second ceiling. A failed workspace
still stops startup immediately rather than spending every workspace's budget.

If the primary repository's Beads issue prefix differs from its repository name,
set `prefix = "existing-prefix"` in `[beads]`. Without it, Jbox uses the
repository name as before. The override applies only to the primary workspace,
not additional repositories. Prefixes must be 1 to 64 ASCII letters, digits,
hyphens, or underscores, starting with a letter or digit. The configured value
must match the existing Beads database prefix; integrity checks still fail closed
on a mismatch.

Retained sessions reuse their saved image. Updating `.jbox.toml` alone cannot
change an old image's hard-coded 60-second bootstrap. With the updated Jbox CLI,
stop a retained session and explicitly restart with
`jbox resume SESSION --refresh-image`. A failed first launch may leave no saved
session, in which case use `jbox run --new PATH`. No host Beads database reset or
integrity-check bypass is needed. Real four-repository validation and its scope
are recorded in the [bootstrap acceptance report](docs/acceptance-bootstrap-timeout-2026-10-27.md).
If a repository tracks server-mode Beads metadata for the host, jbox rewrites
only the isolated guest worktree's copy to embedded mode before importing the
portable JSONL. A stale server database is left intact, not mounted from the
host or mistaken for an initialized embedded guest database.

Fresh guest databases import the staged `issues.jsonl` without probing or
cloning Beads remotes. Jbox leaves the Git upstream and configured Beads remote
in place, even if the remote already has Dolt history.

Run each of the following complete commands from a participating
host repository. Jbox selects its only matching session or presents a picker:

```bash
jbox ls
jbox ls --all
jbox attach
jbox shell
jbox status
jbox diff
jbox resume
jbox accept
jbox accept --all
jbox stop
jbox clean
```

An explicit `jbox attach SESSION` invoked from a participating repository also
opens that repository's guest workspace. When invoked elsewhere, it opens the
session's primary workspace. `jbox resume` likewise attaches after restarting a
stopped guest (including with `--refresh-image`), or attaches immediately if the
guest is already running. An explicit session ID respects the invoking repository;
from outside the session's repositories it opens the primary workspace.

When jbox opens Jcode or a guest shell from an interactive terminal, it first
renders a boxed **📦 JBOX GUEST** marker and sets the terminal title to
`[📦 JBOX] <session> · <workspace>`. This distinguishes the Kata-isolated
session in terminal tabs and window lists. Jcode's native remote header still
identifies the SSH host; jbox does not alter Jcode's own TUI theme.

From inside a host repository, every session-targeting command first finds only
retained sessions whose worktree belongs to that repository. If exactly one
matches, jbox states which worktree it selected and proceeds without a picker.
If several match, it presents the numbered selection UI. This applies to
`attach`, `shell`, `status`, `diff`, `stop`, `accept`, `accept --all`, `rebase`,
`resume`, `clean`, and `ls`. `jbox ls --all` is the explicit global inventory.
Operations that can change lifecycle or Git state still ask for their normal
final confirmation. `jbox accept` defaults to the currently
checked-out branch and accepts only that one repository from a multi-repository
session, avoiding a failed or accidental merge of sibling repositories. Pass a
session explicitly with
`jbox accept <session> --into <branch>` to retain the existing all-repository
acceptance workflow.

When an interactive single-repository `jbox accept` finds that its host branch
and guest branch diverged, it explains that a fast-forward is unavailable and
offers to create a merge immediately. Confirm the merge offer and the normal
final confirmation to proceed. If Git reports conflicts, the host merge is
paused while the jbox session stays available: resolve and stage the files, run
`jbox accept --continue`, or use `jbox accept --abort` to leave the session
unchanged. `--merge` remains available when you want to request a merge up
front, including direct session-ID and `--all` workflows.

`jbox accept --all` adds that all-repository workflow to the repository-scoped
selection UI. Select a session from any participating host repository, inspect
the complete branch plan, and confirm once. By default each host repository is
accepted into its own currently checked-out branch, so a session may span
repositories using different branch names. Pass `--into <branch>` to require
the same target in every repository. Jbox imports and preflights every snapshot
before fast-forwarding any host branch, and a running guest remains available
for further commits and later accepts.

Similarly, `jbox rebase` selects a session through the current repository, then
preflights **every** retained worktree before stopping its shared guest. With no
`--onto`, each worktree rebases onto the branch currently checked out in its own
host repository. `--onto <branch>` applies one explicit branch to every
repository. Jbox prints the complete plan and asks once. When the guest is
running, rebase states clearly that it takes the shared guest offline only
briefly, then automatically restarts it after every rebase succeeds. Attached
Jcode clients may display reconnecting during that maintenance window and then
resume the saved conversation for their repository workspace. Each repository
mount keeps its own Jcode conversation, so reattaching from one project
repository never resumes an agent working in a sibling repository. For an older
multi-repository session with a single shared continuity marker, Jbox retains
that conversation but starts a fresh repository-scoped conversation instead of
guessing its workspace. It never stops a guest
when a sibling has uncommitted work, unresolved conflicts, a detached host
checkout, or an invalid target branch. Git can still discover a content conflict
while rebasing one repository after the guest is stopped. In that case completed
earlier rebases and the stopped session are retained: resolve with `jbox resolve`,
run `git rebase --continue`, then rerun `jbox rebase` to continue the remaining
repositories.

### Synchronizing every project repository

`jbox sync` selects a retained session from any participating checkout, then
plans and operates on **every** repository in that session, including the
primary repository and all `[[repos]]` entries. Each host checkout must be on a
clean branch with a configured upstream. Jbox uses that exact upstream, never
guesses `origin`, and never assumes matching local and remote branch names.

```bash
# From any participating original host checkout, inspect every configured
# upstream, worktree, preview, overlay, and required recovery action.
jbox sync --dry-run

# Checkpoint visible generated-worktree files to session branches, then
# synchronize host branches, rebase guests, fast-forward accept, and push.
jbox sync --checkpoint
```

The first command contacts each configured upstream with a non-mutating fetch
check and prints the complete project plan. If any repository is detached,
dirty, missing an upstream, has a preview or overlay, has an unresolved Git
operation, or cannot reach its upstream, Jbox does not stop the guest or change
any host branch. It reports each blocker and its shortest recovery path. A
normal sync refuses visible guest files unless `--checkpoint` is explicit, so
it never creates an unexpected agent commit.

After confirmation, Jbox freezes a running guest, runs host `pull --rebase`
against each repository's configured upstream, rebases every guest worktree,
and fast-forward accepts each snapshot. Rebasing changes only unpushed local
commit IDs, never uses a force push, and stops for reviewed conflict resolution.
Jbox asks separately before pushing because independent remotes cannot be
atomic. Pass `--yes` only when both local rewrites and every normal push are
intended.

If Git pauses or a later remote push is rejected, the session remains stopped
with a durable per-repository synchronization journal. Resolve and stage the
reported rebase, run `git rebase --continue`, then run `jbox sync --continue`
from the affected original checkout. A continuation retries only unfinished
repositories. When a remote moved after local acceptance, it rebases the host
again and realigns the clean accepted guest branch before retrying the push, so
it does not duplicate guest commits. `jbox sync --abort` aborts paused rebases
only. It intentionally retains host updates, accepted commits, and any pushes
that already completed. While this journal exists, `jbox resume` and
`jbox clean` refuse so a new guest lifetime or cleanup cannot bypass unfinished
remote synchronization.

Attach and shell consider running worktrees and begin in the selected guest
mount. Status and diff inspect only that worktree. Stop and clean remain
operations on the whole development machine, so their confirmations state how
many sibling repository worktrees they affect. `jbox clean --all` retains the
previous all-session maintenance workflow.

`jbox resume` considers stopped retained sessions containing the current
repository, then starts the selected session with its existing worktrees and pinned
image. It creates fresh per-session SSH credentials and reuses completed
session-local skills. To recover from a guest image startup bug after upgrading
jbox, run `jbox resume <session> --refresh-image`. This explicitly rebuilds the
image from the current configuration and jbox code, and changes the session's
pinned image only after startup succeeds. Without the flag, resume never rebuilds
the image.

### Jcode client/server version mismatch

The client runs on the host, while the server runs the Jcode version baked into
the guest image. Upgrading local Jcode does not update an already-running or
retained guest. Before attaching, jbox checks both versions, including their
build identity, and refuses a mismatch rather than sending unsupported protocol
requests such as `account_usage` to an older server. A failed version query also
leaves the guest running without launching the client.
Jbox disables automatic Jcode update checks for its daemon and client launches,
keeping the selected image/client pair stable until an explicit upgrade.

After installing the updated jbox, explicitly stop and refresh the affected
session from a participating repository:

```bash
jbox stop <session>
jbox resume <session> --refresh-image
```

The refresh keeps the existing worktrees and session branches. Saved Jcode
conversations resume when `jcode.persistent_credentials = true` (the default).
With persistence disabled, stopping the guest discards its tmpfs-only Jcode
history. Review and checkpoint any dirty worktrees when prompted. Jbox never
automatically restarts a running guest to resolve a mismatch.

To preserve data, resume refuses a
retained worktree with uncommitted changes because recreating guest-only Git
metadata requires a hard reset. In an interactive terminal, jbox lists those
worktrees and offers to checkpoint their changes onto only their session
branches before resuming. Declining leaves all files and branches unchanged, so
you may instead commit or stash manually. `jbox resume <session>` is available for a direct
selection. If Docker or Kata stops a guest outside jbox, the next jbox command
detects the stale runtime, imports its committed guest history, marks the
session stopped, and makes it resumable. Transient Beads coordination locks do
not count as user changes. In Beads-bootstrapped worktrees, an untracked
`.beads/dolt-server-config.yaml` matching the generated localhost configuration
for that guest mount is also runtime state: it neither blocks synchronization
nor enters a checkpoint. Tracked, explicitly staged, symlinked, or unrecognized
configurations remain ordinary project work. Unknown Beads output formats fail
closed and remain visible for review. A generated config may be rewritten with
a different valid local port and still count as runtime state. To preserve a
custom ignored config in checkpoints, review it and explicitly stage it with
`git add -f` first. Overlays and previews do not yet preserve newly staged
ignored files; commit them to the session branch before using those workflows.

If a retained worktree has a paused rebase or merge, jbox never checkpoints
conflict markers. From the affected host repository run `jbox resolve` and
select its worktree. This opens a **local host shell** in the generated
worktree, without starting a guest or mounting another path. Resolve and stage
the files, run `git rebase --continue` or `git merge --continue`, exit, then
run `jbox resume`.
restart from any directory.

When a session branch has been fast-forwarded or otherwise merged into another
local host branch, selectors label it `accepted` and `jbox clean` permits its
removal. A branch with uncommitted files or commits not reachable from another
local branch remains `changes` and still requires `--force`.

The current `.jbox.toml` must still resolve to the same repositories and guest
mount locations as when the session was created. If it does not, jbox leaves
the retained worktrees untouched and asks you to inspect, accept, or clean them
before creating a new session.

`jbox accept <session> --into <branch>` accepts the latest **committed** snapshot
from every session repository into the named local host branch without stopping
the guest. The target branch must already be checked out and clean in every
host repository, and acceptance is fast-forward only by default. Uncommitted
guest changes remain in the retained session and later commits can be accepted
again. A normal refusal never changes the host checkout.

### Accepting dirty work safely

Choose an explicit mode for the type of work that needs preserving:

```bash
# Commit visible agent changes in the generated jbox worktree, then accept it
# into the current host branch.
jbox accept --checkpoint

# Preserve tracked and untracked edits in the normal host checkout, accept a
# fast-forward snapshot, then reapply those edits.
jbox accept --stash-host

# Explicitly merge a guest snapshot into a diverged host branch.
jbox accept --merge
jbox accept --stash-host --merge
```

`--checkpoint` commits only the generated jbox worktree. It never stages or
commits files in the normal host checkout. It refuses a detached worktree or
an unresolved merge/rebase rather than forcing a commit. `--stash-host` uses a
named, recoverable Git stash and drops it only after a successful reapply.

### Previewing host-native changes

For the common edit-test-accept loop, use `preview` rather than `overlay`.
`preview` stops the guest and opens a local host shell in a disposable
worktree containing the session's current committed and uncommitted changes.
The original host checkout remains clean.

```bash
# From the original host repository, create a host-native preview and run tests.
jbox preview

# A preview that did not change source files closes, restarts the guest, and
# reconnects to the recorded Jcode conversation automatically. If source files
# changed, exit leaves the preview open for the explicit acceptance below.

# From the original host repository, make preview edits authoritative and
# accept them into the currently checked-out host branch.
jbox accept

# Or discard the old preview and create a fresh one from the retained session.
jbox preview

# Resume the Jcode guest after accepting the preview.
jbox resume
```

When the preview shell exits with no visible source changes, Jbox discards the
pristine preview, restarts the guest, and reopens the recorded Jcode
conversation. This keeps a test-only preview from ending the active Jcode
workflow. When it contains edits or commits, it remains open and the guest
stays stopped so those changes cannot be silently adopted: run
repository-scoped `jbox accept` to checkpoint and adopt its exact state, then
run `jbox resume` to return to Jcode. Running `jbox preview` again asks before
discarding preview edits and rebuilding it. `jbox resume` and `jbox clean`
refuse while a changed preview exists, preventing an unreviewed preview from
being silently lost. Preview checkpoint commits use the configured Jbox Git
author, including any `.jbox.toml` override. `jbox overlay` remains available
for one-off patch testing of the primary checkout.

If `--merge` creates a host conflict, acceptance is **paused**, not discarded:
jbox lists every unresolved host file and retains the jbox session branch.
Resolve and stage the files in the host checkout, then run
`jbox accept --continue` and choose the matching worktree to create the merge
commit. To abandon only the host-side merge while retaining the jbox worktree,
run `jbox accept --abort` and choose that worktree. Neither option stops the

An internal detached watcher checks TTL every minute. TTL uses the most recent create, attach, shell, or accept timestamp. Expiry stops the guest and retains its worktrees. `jbox clean` refuses when a worktree has staged, unstaged, untracked, or post-base commits unless `--force` is explicit.

Before removing an isolated guest worktree, jbox imports its committed session
snapshot into the host session branch. If unrelated broken Git refs (for example,
`refs/codex/turn-diffs/...`) block the normal fetch, jbox falls back to transferring
only the snapshot's reachable objects without changing those refs. The imported
history must be complete and fast-forward the retained host snapshot. If required
objects are missing or publication fails, the worktree is retained even with
`--force`. This fallback can require temporary disk space for a full history pack
on the session filesystem. It does not repair unrelated broken refs, and `--force`
can still discard uncommitted guest files.

## `.jbox.toml`

Configuration lives in the primary repository root. Unknown fields and malformed paths fail closed.

```toml
version = 1

[runtime]
backend = "kata"

[resources]
cpus = 8
memory = "16G"
disk = "40G"   # recorded for future VM disk sizing, not enforced by Docker/Kata yet
ttl = "24h"

[beads]
bootstrap_timeout_seconds = 180 # Per workspace, including all integrity checks. Valid: 1..3600.

[image]
dockerfile = ".jbox/Dockerfile"

[workspace]
mount = "/workspace/project"

[[repos]]
path = "../infrastructure"
mount = "/workspace/infrastructure"

[[repos]]
path = "../api"
mount = "/workspace/api"

[network]
internet = true
host = false
lan = false

[jcode]
persistent_credentials = true
# Omit an individual key to inherit that setting from the host Jcode client.
default_provider = "claude"
default_model = "claude-opus-5-5"

[git]
network = true
# Prevent the legacy Jbox SSH identity and broad host GH passthrough from
# bypassing this repository-scoped policy.
credentials = "none"

[git.author]
# Uses host global Git user.name and user.email without mounting ~/.gitconfig.
inherit_host = true
# name = "Override Name"
# email = "override@example.com"

[[mounts]]
source = "./test-data"
target = "/data"
writable = false
```

Each repository is resolved and canonicalized before `git worktree add -b jbox/<session>/<repo>`. A dirty original checkout is safe: the worktree starts at its `HEAD`, not its uncommitted state. Submodules are initialized in the worktree. The host checkout itself is not mounted.

To deliberately bring current work in, use `jbox run --include-host-changes`. Jbox builds a private Git patch using a temporary index, then applies it only to its generated worktree. It includes staged, unstaged, and nonignored untracked files without writing to the host checkout. The guest sees the combined snapshot as ordinary **unstaged** work, so its original staged/unstaged split is normalized. Ignored files and changes inside nested submodules are not transferred. Because the host remains dirty, use `jbox accept --stash-host` when accepting a guest checkpoint that touches the same paths, or commit/stash the host work yourself first. Use an explicit `[[mounts]]` entry for large generated or ignored artifacts that should be available in a guest. A subdirectory of an original checkout, such as `../classy/reference`, can be mounted read-only. This shares live host data, not a snapshot: host changes to those artifacts become visible in the guest.

To test **uncommitted guest changes** with host-native tooling, run this from the participating original checkout:

```bash
jbox overlay
# run native tests against the temporary host overlay
jbox overlay --undo
```

`overlay` refuses a dirty or advanced host checkout, saves a private reversible patch under the retained session, and applies the guest changes as unstaged host files. `--undo` reverses only that patch, preserving unrelated test output. If the same overlaid files were edited while testing, undo refuses rather than overwrite them. Resolve those edits first, then retry. Jbox will not clean a session while its overlay remains active.

With no `image.dockerfile`, jbox copies the locally installed `jcode` launcher and distribution binary into a cached local Debian-based image. This bakes jcode, Git, certificates, SSH client/server, Bash, and the jbox guest entrypoint into the image. The image tag includes the local UID/GID so the guest workspace is writable without mounting host account state. For a project Dockerfile, jbox resolves that host-specific base and supplies it as `JBOX_BASE_IMAGE` automatically:

```dockerfile
ARG JBOX_BASE_IMAGE
FROM ${JBOX_BASE_IMAGE}
RUN apt-get update && apt-get install -y --no-install-recommends ripgrep
```

Project image tags include the Dockerfile SHA-256 and are reused when unchanged.

## Security model and current limitations

Implemented invariants:

- The original checkout root is never passed to Docker. Only jbox-owned worktrees under `$XDG_DATA_HOME/jbox/sessions/<id>/worktrees` are mounted writable. Explicit read-only extra mounts may expose selected original-checkout subdirectories.
- User-configured extra mounts canonicalize symlinks and reject original repository roots and their ancestors, writable descendants, and Git metadata. Read-only subdirectories of an original checkout are allowed for artifacts. Mounts still reject paths equal to, within, or containing protected credential/configuration directories, XDG-derived jbox state/cache, runtime sockets, or host system/device trees. This includes `$HOME`, `$HOME/.ssh`, `$HOME/.aws`, the active XDG configuration directory, `/run/user`, SSH-agent paths, Docker/Podman sockets, and `/`. Direct socket/device mounts are rejected. Jbox's own narrowly scoped worktree and credential mounts are separate from this extra-mount policy.
- Extra mounts default to read-only. Guest targets must be absolute, non-root paths without traversal components.
- Containers use Kata, drop all Linux capabilities and add back only `SETGID`, `SETUID`, `SYS_CHROOT`, `CHOWN`, `AUDIT_WRITE`, and `KILL`. Debian `sshd` needs these to drop privileges, use its pre-auth chroot, allocate an interactive PTY, write its guest audit record, and clean up a UID-switched session. They also use `no-new-privileges`, a read-only root filesystem, restrictive tmpfs mounts, a PID limit, and no `--privileged`, devices, SSH-agent forwarding, or runtime socket mounts.
- SSH is published to a session-specific `127.0.0.0/8` loopback address. Every session has a fresh local bridge SSH key and dedicated local SSH agent, stored 0600/0700 in its session directory.
- Current jcode native SSH uses the normal OpenSSH known-hosts database and has no per-connection known-hosts option. jbox therefore appends a tagged, session-specific loopback host key (`# jbox:<session>`) to the host's `~/.ssh/known_hosts`, then removes exactly that tagged entry on `stop` or `clean`. It never mounts the host `.ssh` directory or forwards its SSH agent to the guest.
- Jcode auth persists only in `$XDG_DATA_HOME/jbox/credentials/jcode`, not the user's normal jcode configuration. The first guest login populates this dedicated state.
- Git defaults to a newly generated dedicated SSH key at `$XDG_DATA_HOME/jbox/credentials/git/id_ed25519`, not a copied host key or forwarded agent. Register its `.pub` file with the Git provider before guest `git push` works.
- Guest worktrees receive only `user.name` and `user.email` from the host global Git configuration. jbox writes those values to the isolated guest Git metadata and never mounts the host `.gitconfig`. `[git.author]` can override either field per project.

### GitHub CLI HTTPS credential mode

Set `git.credentials = "github-cli"` to let a guest authenticate to GitHub over
HTTPS using an existing host `gh auth login`. jbox mounts only
`$XDG_CONFIG_HOME/gh/hosts.yml` read-only at the guest's GitHub CLI location and
uses `gh auth setup-git` to configure Git's HTTPS credential helper. It does not
mount the rest of the GitHub CLI configuration, any Git credential helper store,
`~/.ssh`, or an SSH agent. In this mode jbox does not create or mount its
dedicated Git SSH key. The guest can use the bearer token in `hosts.yml`, so
enable this only for a Kata guest and repository configuration you trust.

### Repository-scoped GitHub profiles and grants

New configurations can describe the intended GitHub account and the exact
repository operations it may perform with `[[git.credential_profiles]]` and
`[[git.repository_grants]]`. Profile capability fields are an expectation for
the externally-issued credential. A grant is constrained to one exact
`OWNER/REPO`, names its profile, and declares the Git, pull-request, Actions,
and checks capabilities plus permitted operations. Jbox validates that the
declarations are internally consistent, including that a grant cannot ask for
more than its profile declares.

```toml
[git]
network = true
credentials = "none"

[[git.credential_profiles]]
name = "project-maintainer"
provider = "github-cli"
host = "github.com"
account = "example-maintainer"
storage = "jbox-managed"
expected_contents = "write"
expected_pull_requests = "write"
expected_actions = "read"

[[git.repository_grants]]
id = "project"
repository = "example-org/example-project"
remote = "origin"
credential_profile = "project-maintainer"
delivery = "guest-passthrough"
git = "write"
pull_requests = "write"
actions = "read"
checks = "read"
allowed_operations = ["clone", "fetch", "push-branch", "pr-view", "pr-status", "ci-view", "pr-create", "pr-update"]
allowed_push_ref_prefixes = ["refs/heads/jbox/"]
protected_refs = ["refs/heads/main"]
force_push = false
merge = "deny"
```

This is a migration path away from `git.credentials = "github-cli"`, not a
way to downscope its existing host token. `git.credential_profiles` therefore
requires `git.credentials = "none"`: Jbox will neither mount the legacy
dedicated SSH identity nor the complete host `gh` token store beside the scoped
profile.

Authenticate the named account with the host GitHub CLI. On a **new** session,
Jbox reads only that TOML-selected account through `gh`, writes an isolated
single-account profile below Jbox-managed state, and mounts it read-only in the
guest. No manual import command is needed for normal launch:

```bash
jbox .
jbox credentials github status example-maintainer
```

Provisioning asks `gh` for **only** the named account and writes a
single-account, mode-0600 `hosts.yml`. It never modifies the host GH
configuration. Existing valid managed profiles are retained, including over
session resume, so a host credential is never silently refreshed into a
long-lived guest. Use `jbox credentials github import example-maintainer --yes
--replace` only when you deliberately want to refresh the managed copy.

A session may select only one guest-passthrough profile, so project and private
grants that need guest access must share a least-privilege account. Skills,
including `private = true` sources, are fetched on the host and need no profile
or grant.

A guest-passthrough profile gives guest programs a usable bearer token. Obtain
a new fine-grained GitHub token restricted to the declared account,
repositories, and minimum permissions before using it. TOML declarations do
not reduce the permissions embedded in a token that a guest can read, nor can
they prevent arbitrary guest `gh` commands that the token itself permits.
GitHub's actual fine-grained token permissions, repository access, and branch
protections are the enforcement boundary.

`brokered` delivery is reserved for host-side control-plane work. Brokered
credentials are never mounted into the guest, and Jbox does not yet execute any
remote brokered action. It does provide an auditable, no-network preflight that
checks an exact configured remote, its GitHub `OWNER/REPO` URL, the requested
operation, and any push-ref restrictions against the session's frozen policy:

```bash
jbox policy plan SESSION_ID --repository jbox --remote origin --operation push-branch --ref refs/heads/jbox/example
jbox policy plans SESSION_ID
```

Each allowed or denied dry run is stored in that session's state journal. It
does not read a credential, invoke `gh`, push, create a pull request, or query
GitHub. A future remote brokered merge requires `merge = "user-confirmed"`, a
brokered delivery grant, and pull-request write capability. It must still
obtain explicit user confirmation before merging. Jbox freezes the complete
resolved policy in each session and rejects a resume if `.jbox.toml` changes
it, preventing a retained guest from silently gaining new policy authority.

### Explicit local provider import

Jcode's built-in SSH import only transfers selected Jcode-managed OpenAI or Claude OAuth logins. To make the other supported locally configured providers available to **new** jbox guests, use the explicit jbox importer:

```bash
jbox credentials import --all        # preview only, copies nothing
jbox credentials import --all --yes  # one-time copy into jbox-managed state
```

It copies only a documented allowlist of provider credential stores: Jcode OAuth files, Jcode provider `*.env` API-key files, and supported external stores for Codex, Claude Code, Gemini CLI, GitHub Copilot, OpenCode, pi, OpenClaw, and Hermes. Jcode-managed files and API-key files become available directly. External-client stores are staged at their documented guest paths for Jcode's guest-side external-source consent flow, so they are not claimed configured until `jcode auth status --json` in the guest reports them available. It never mounts or copies `~/.ssh`, arbitrary Jcode configuration, shell configuration, keyrings, or an entire home directory. Existing jbox-managed credential copies are retained unless `--replace` is explicit. The copied credentials live under `$XDG_DATA_HOME/jbox/credentials/jcode`, owned 0700 with files mode 0600, and are mounted into guests from there rather than from the host locations.

The operation intentionally requires `--yes` because it gives the disposable guest usable provider credentials. Credentials can refresh independently and OAuth refresh-token rotation can invalidate a host login. Host-local endpoint providers such as LM Studio are not imported because the guest's `localhost` is not the host and `host = false` forbids relying on that connection.

**Network limitation:** Docker's normal bridge provides the required Internet access, but it cannot by itself prove host and LAN denial. jbox does not claim that it can. Apply host firewall rules to the Docker bridge before treating `host = false` and `lan = false` as strict policy. Docker discards published SSH ports on `--network none`, so `internet = false` now fails before any guest or worktree is created rather than waiting for an impossible port. Jbox does not silently grant Internet access to work around this restriction. Offline SSH transport needs a different network backend.

**Resource limitation:** CPU and memory limits are enforced by Docker. The declared disk size is retained in state/config but not enforced by the Docker/Kata MVP.

## Verification

```bash
cargo fmt --check
cargo test
cargo clippy -- -D warnings
cargo run -- doctor
```

The test suite verifies TTL/config path validation and proves that a worktree starts from `HEAD` rather than a dirty host checkout. End-to-end validation on the target host booted a Kata guest, connected the local jcode TUI through the managed loopback SSH bridge, verified the guest jcode daemon and Git worktree, and then exercised `status`, `stop`, and safe `clean`.

### OpenAI transport in SSH guests

If OpenAI requests stall over WebSocket with concurrent guests, select HTTPS
in the project configuration (Jcode's `/account` command may be unavailable
in SSH mode):

```toml
[jcode]
openai_transport = "https"
```

Accepted values are `auto`, `https`, and `websocket`. Omitting the setting keeps
Jcode's default. The setting is written into the guest's session configuration
on launch. Existing retained sessions keep their saved configuration; use a new
session to apply the project setting. HTTPS uses the existing OAuth login.
This is a transport workaround, not a confirmed fix for concurrency failures.
