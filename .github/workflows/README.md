# Workflows

| Workflow | Runs on | What it does |
| --- | --- | --- |
| [`ci.yml`](ci.yml), `check` job | Every pull request, every push to `main` and on demand | `cargo fmt --all --check`, `cargo clippy --all-targets --locked -- -D warnings`, `cargo test --locked --no-fail-fast` and `cargo build --release --locked` on Ubuntu, macOS and Windows, then one end-to-end run of the release binary with [`scripts/e2e.sh`](../../scripts/e2e.sh) |
| [`ci.yml`](ci.yml), `msrv` job | The same triggers | `cargo check --all-targets` on Rust 1.89, the `rust-version` in `Cargo.toml`, on Ubuntu only to keep it cheap |
| [`ci.yml`](ci.yml), `build` job | The same triggers | A release build for each published target: macOS arm64 and x86_64, Linux x86_64 and aarch64 (musl) and Windows x86_64. The Windows binary is then run in a Windows container without the Visual C++ runtime, since the runner has it installed and would hide a binary that needs it. Each binary is kept as a workflow artefact for seven days |
| [`ci.yml`](ci.yml), `app` job | The same triggers | Clippy, tests and a release build of the menu bar app in [`app/`](../../app/README.md) on macOS, Windows and Ubuntu. The Ubuntu job installs WebKitGTK and libayatana-appindicator with apt first |
| [`ci.yml`](ci.yml), `advisories` job | Every pull request, every push to `main`, on demand and every Monday at 06:17 UTC | `cargo deny check advisories` on the command line crate and on the menu bar app with [`deny.toml`](../../deny.toml). A known vulnerability, an unsound or unmaintained crate or a yanked version in either lockfile fails it unless `deny.toml` accepts it with a reason. The Monday run skips every other job |
| [`codeql.yml`](codeql.yml) | Every pull request, every push to `main`, on demand and every Wednesday at 05:41 UTC | CodeQL on the Rust code, the workflows, the menu bar app's JavaScript and the Homebrew formula's Ruby, with no build. It replaces GitHub's default setup, which does not offer Rust |
| [`release.yml`](release.yml), `version`, `build`, `attest`, `attach`, `package` and `publish` jobs | A pushed `v*` tag | Checks the tag against `Cargo.toml`, builds the same five targets and packages each with the docs. A Windows binary that needs the Visual C++ runtime stops the release. `attest` signs a build provenance attestation for every archive and its sha256 sum. `attach` then adds them to the existing GitHub release for the tag with `gh release upload`. `package` runs `cargo package --locked` beside the builds and `publish` publishes the crate to crates.io once both `attach` and `package` have passed |
| [`release.yml`](release.yml), `app`, `attest-app` and `attach-app` jobs | The same tag, beside the command line builds | Builds the menu bar app with the Tauri CLI: a universal macOS `.app` in a zip, a Windows NSIS installer and a Linux `.deb` and AppImage built on Ubuntu 22.04. Each gets a sha256 file. `attest-app` signs a build provenance attestation for every bundle and sum, then `attach-app` attaches all of them to the release. The bundles are not code signed. Nothing else waits for these jobs, so a failed app build never holds up crates.io, Homebrew or winget |
| [`release.yml`](release.yml), `homebrew` job | The same tag, once the files are attached | Fills [`packaging/homebrew/footprints.rb`](../../packaging/homebrew/footprints.rb) from the release's `.sha256` files with [`packaging/fill-checksums.sh`](../../packaging/fill-checksums.sh) then writes it to `Formula/footprints.rb` on the main branch of `zaccesss/homebrew-tap` as a Zac Bot commit. Skipped with a note in the run summary when the `TAP_TOKEN` secret is missing. A failed update is a warning that never fails the run |
| [`release.yml`](release.yml), `winget` job | The same tag, once the files are attached | Opens the pull request for the new version of `zaccesss.Footprints` in `microsoft/winget-pkgs` from the `zaccesss/winget-pkgs` fork with `vedantmgoyal9/winget-releaser`. Skipped with a note in the run summary when the `WINGET_TOKEN` secret is missing or the package is not in winget yet |

All three operating systems run because the capture code differs between them. macOS clones files
with APFS `clonefile` and watches with FSEvents. Linux reflinks or copies files and watches with
inotify. Windows copies files and watches with ReadDirectoryChangesW. The tests use temporary
directories only and set `FOOTPRINTS_HOME` to one, so a run never touches a real ledger. On
Windows the `check` job puts Git for Windows' `usr\bin` on the path, since the tests drive the
wrapper with small `sh` scripts.

`ci.yml` has no secrets and only read access to the repository contents. Its concurrency group
includes the event name, so the Monday advisory run and a push to `main` never cancel each other.
Every action in both workflows is pinned to a full commit SHA with its version in a comment.

The release workflow never creates a GitHub release. The release is made by a maintainer from a
signed tag. The workflow waits up to 10 minutes for it before attaching files. Its `attach` and
`attach-app` jobs are the only ones with write access to contents, used only to attach those
files. The `homebrew` and `winget` jobs write to other repositories with their own tokens and
only read this one.

No job that compiles code holds an OIDC token. The `build`, `app` and `package` jobs run every
dependency's build script and procedural macro (and the app build runs the Tauri CLI from npm), so
they only read the repository and none of them restores a cache. The `attest` and `attest-app`
jobs download the files those builds made, check the count and sign a build provenance
attestation for each with `actions/attest`. They are the only jobs with `attestations: write`.
`attach` waits for `attest` and `attach-app` waits for `attest-app`, so no file reaches the
release before its attestation exists. Anyone can check a downloaded file with
`gh attestation verify <file> --repo zaccesss/footprints`.

Its `publish` job uses crates.io Trusted Publishing. It runs in the `crates-io` environment with
`id-token: write`. `rust-lang/crates-io-auth-action` swaps GitHub's OIDC token for a
short-lived crates.io token, so no crates.io token is stored as a secret. The `package` job runs
`cargo package --locked` beside the builds with read access only, which builds the crate from its
`.crate` file. `publish` then runs `cargo publish --no-verify --locked`, which packages and uploads
without compiling, so no dependency code runs in the job that can ask for a token. It runs only
after every platform's files are attached and `package` has passed. When the version in
`Cargo.toml` is already on crates.io the job skips publishing and says so in the run summary.

## Homebrew and winget

Both jobs run after `attach` and neither blocks the crates.io publish. Each checks for its secret
first. A missing secret skips the job with a note in the run summary, so the release itself still
succeeds. A tap update that fails is reported as a warning in the run summary without failing the
run. A `winget` submission that fails, such as one with a wrong `WINGET_TOKEN`, is reported as a
warning in the same way.

| Secret | Kind | Scope | Used by |
| --- | --- | --- | --- |
| `TAP_TOKEN` | Fine-grained personal access token from the account that owns the tap | Only `zaccesss/homebrew-tap`, with Contents read and write | `homebrew` |
| `WINGET_TOKEN` | Classic personal access token | `public_repo` | `winget` |

The `homebrew` job copies `packaging/` to a temporary folder and moves the copy to the tag's
version first, so the formula template does not have to be bumped by hand before a release.
The job writes straight to the tap's `main`, which the tap's ruleset allows for the admin role.
Through the GitHub API alone it:

1. Stops early when `Formula/footprints.rb` in the tap already matches the filled formula.
2. Writes `Formula/footprints.rb` on `main` as a commit by `Zac Bot <automation@isaacadjei.me>`.

The `winget` job uses
[winget-releaser](https://github.com/vedantmgoyal9/winget-releaser), pinned to a commit. It runs
[Komac](https://github.com/russellbanks/Komac), which reads the newest accepted manifests of
`zaccesss.Footprints`, swaps in the new zip and its sum, then opens the pull request from the
`zaccesss/winget-pkgs` fork. Komac can only update a package that already exists. The first
version was submitted by hand, so until that pull request is accepted the job finds no package
and skips. The winget maintainers review every pull request, which usually takes a day or two.

> [!NOTE]
> crates.io can only add a trusted publisher to a crate that already exists, so the first publish
> of `footprints` (0.1.0) was done once by hand with `cargo publish`. The trusted publisher was
> then added on the crate's settings page on crates.io: repository `zaccesss/footprints`,
> workflow `release.yml` and environment `crates-io`. Every release since 0.2.0 has published
> through it. A fork that publishes its own crate needs the same steps and its own `crates-io`
> environment.
