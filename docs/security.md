# Supply Chain Security

Supply chain security starts with a simple assumption: even when your own code is correct, the packages you install can still become the attack path.

Typical risks include:

- compromised or tampered artifacts;
- hostile or hijacked upstream releases;
- newly published packages that later turn out to be malicious or broken;
- known-vulnerable dependencies that stay in your environment because nothing forces an update;
- poor visibility into what actually changed between one environment revision and the next.

Pixi does not eliminate these risks, and it does not include an advisory notification system. What it does provide is a set of practical controls that help you reduce exposure, review changes more clearly, and respond faster when something goes wrong, including an [audit of the lock file](#auditing-for-vulnerabilities) against vulnerability databases.

These risks fall into two broad categories, each requiring a different response:

- **A newly published package is malicious or broken.** The threat arrives with a future install. Steps like `exclude-newer` (step 2) and lock file review (step 1) help you avoid pulling it in.
- **A package you already depend on is found to be vulnerable.** The threat is already in your environment. You can detect this by [auditing the lock file](#auditing-for-vulnerabilities) or scanning your installed environment on a recurring schedule (step 5), and then respond by constraining or overriding dependencies (step 3). GitHub Dependabot already [supports conda as an ecosystem](https://docs.github.com/en/code-security/reference/supply-chain-security/supported-ecosystems-and-repositories#supported-ecosystems-maintained-by-github), though lock file based update support is not yet available.

This is the security model we recommend, step by step:

1. make dependency resolution reproducible and reviewable;
2. delay very fresh uploads when a cooldown is appropriate;
3. respond to advisories by constraining or overriding dependencies;
4. treat package installation and activation hooks as code execution surfaces;
5. scan the installed environment on a schedule with tooling that understands what is actually on disk;
6. add attestations when you publish your own artifacts.

## 1. Make Dependency Resolution Reproducible

Keep `pixi.lock` under version control, review lock file diffs in pull requests, and treat unexpected artifact changes as a security-relevant event. Pixi records the fully resolved environment in `pixi.lock`, including the exact artifacts that were selected, so future installs use those locked artifacts instead of "whatever is newest right now". That reduces the risk of silent dependency drift and gives you a stable review surface: if a dependency changes, the lock file changes too.

Pixi verifies locked package checksums when package artifacts are installed or reused from cache.

- **Conda packages from channels:** Pixi checks the package checksum recorded in `pixi.lock`.
- **PyPI registry packages:** Pixi checks wheels and sdists against the `sha256` recorded in `pixi.lock`.
- **Source dependencies:** Conda or PyPI dependencies built from git, direct URLs, or local paths are not covered by locked package checksum verification.
  Treat the source location and build backend as trusted code.

Already-installed environments are not retroactively re-verified.
After upgrading to a Pixi version with PyPI checksum enforcement, PyPI wheels cached by older versions carry no recorded checksum and are re-downloaded once.

To review lock file changes between commits in a human-readable way, you can use [`pixi-diff`](integration/extensions/pixi_diff.md) directly or integrate the output into CI with [`pixi-diff-to-markdown`](integration/ci/updates_github_actions.md).

For example:

```bash
# bash / zsh
pixi diff --before <(git show HEAD~20:pixi.lock) --after pixi.lock | pixi diff-to-markdown

# fish
pixi diff --before (git show HEAD~20:pixi.lock | psub) --after pixi.lock | pixi diff-to-markdown
```

## 2. Delay Fresh Uploads With `exclude-newer`

Use [`exclude-newer`](reference/pixi_manifest.md#exclude-newer-optional) to put a short delay on packages from public channels by default, then carve out exceptions only for artifacts you control or urgent security fixes that you have explicitly reviewed. This is a practical defense against compromised releases, rushed hostile uploads, or ecosystem incidents where a bad package is published and only detected shortly afterwards.

The delay is useful even when public ecosystems already run security checks, because those checks are often asynchronous. Package indexes may publish first and only then run third-party analysis that later flags a release. A cooldown of a few days gives those external checks, user reports, and ecosystem response processes time to surface problems before your resolver consumes the new artifact. Pixi can apply that delay across your workspace and still let you opt specific channels or packages back in immediately when needed, which is useful when you want a conservative trust window for public ecosystems while still allowing trusted internal channels or urgent fixes through without delay.

```toml
[workspace]
name = "my-workspace"
channels = [
  "conda-forge",
  # get most recent versions of packages you control
  { channel = "https://prefix.dev/my-internal-channel", exclude-newer = "0d" },
]
platforms = ["linux-64", "osx-arm64", "win-64"]

[workspace.exclude-newer]
cutoff = "14d"

[workspace.exclude-newer.exemptions]
# CVE-XXXX-YYYY: allow the reviewed fixed release immediately
python = { version = "==3.12.12", cutoff = "2026-10-27T14:03:11Z" }
# CVE-XXXX-YYYY: allow the reviewed fixed release immediately
openssl = { version = "==3.5.1", cutoff = "2026-10-27T14:03:11Z" }

[dependencies]
python = "3.12.*"
```

In that example:

- all packages are delayed by 14 days by default;
- packages from the internal channel are not delayed;
- the fixed releases of `openssl` and `python` that were published when they were reviewed are allowed through immediately, even if they are fresh, while every other release of those packages keeps the delay.
  A build of the same version that is published later, e.g. by a compromised account, also keeps the delay.

To let a reviewed fix through, exempt it and update the package:

```shell
pixi workspace exclude-newer exempt openssl==3.5.1
pixi update openssl
```

The exemption gets the current time as its cutoff.
Once that cutoff is older than 14 days, the exemption has no effect anymore and `pixi workspace exclude-newer prune` removes it.

!!! tip "CEP for `upload_timestamp` in repodata"
    There is also an in-progress proposal, [conda/ceps#154](https://github.com/conda/ceps/pull/154), to include upload timestamps in `repodata.json`. If adopted, that would let tools consume channel-provided upload times directly and harden this workflow against spoofed timestamp entries from conda-forge itself.
    Once this CEP is implemented, Pixi will switch the behavior of `exclude-newer` to use the `upload_timestamp` instead of the `timestamp`.

## 3. Respond To Advisories With Constraints And Overrides

When an advisory lands, update to the fixed version first. If the fix is fresh, [exempt](reference/pixi_manifest.md#exemptions) the fixed release from `exclude-newer` after reviewing it, as shown above, so you can adopt it immediately without relaxing the cutoff for anything else. If another dependency prevents the solver from reaching the non-vulnerable version, Pixi supports [`dependency-overrides`](advanced/override.md) for PyPI packages.

To rule out the vulnerable releases of a transitive dependency without adding it as a dependency, add a lower bound to [`[constraints]`](reference/pixi_manifest.md#constraints) for conda packages or to [`[pypi-constraints]`](reference/pixi_manifest.md#pypi-constraints) for PyPI packages, e.g. `urllib3 = ">=2.2.2"`.
Unlike overrides, constraints never relax other requirements, so the solve fails instead of silently picking an incompatible version.
A platform-specific constraint for the same package in the same feature replaces the generic one, so repeat the lower bound there, e.g. `[target.linux-64.pypi-constraints] urllib3 = ">=2.2.2,<3"`.

This is how you respond when a vulnerable version is already known, especially if transitive dependency bounds would otherwise keep you stuck on an affected release. Overrides let you force dependency requirements during resolution so the solver can select a safe version even if upstream packages have not caught up yet. They are complementary to `exclude-newer`: `exclude-newer` reduces exposure to newly uploaded artifacts, while constraints, `exclude-newer` exemptions, and overrides help you respond once a vulnerable version is already known.

!!! note "PyPI-only for now"
    We are planning to support a similar feature like this for Conda packages as well. For more information, see [pixi#4891](https://github.com/prefix-dev/pixi/issues/4891).

```toml
[pypi-options.dependency-overrides]
# force all packages to depend on urllib3 >=2.2.2
urllib3 = ">=2.2.2"
```

Do not trust overrides blindly. In the best case, maintainers publish a patch release on the same minor version you are already using, so the compatibility risk stays small. In practice, the available fix can sometimes be in a newer major version, and forcing that version through an override can break compatibility with other packages. Treat overrides as a short-term mitigation: apply the smallest possible change, test the affected environment, and remove the override once upstream metadata or upstream releases make it unnecessary.

### Recommended Workflow For A Conda Package CVE

Suppose an advisory says that `openssl` releases before `3.5.4` are affected, and `3.5.4` was published yesterday.

```shell
# 1. Check which environments are affected. Exits non-zero if any locked openssl is older than 3.5.4.
pixi lock --check --with-constraint 'openssl>=3.5.4'

# 2. After reviewing the fixed release, let it through the exclude-newer cutoff.
pixi workspace exclude-newer exempt openssl==3.5.4

# 3. Move the affected environments to a fixed release, changing as few other packages as possible.
pixi lock --with-constraint 'openssl>=3.5.4'
```

[`pixi lock --with-constraint`](reference/cli/pixi/lock.md#arg---with-constraint) applies to all environments without editing the manifest.
Use `--dry-run` to preview the diff or `--json` for machine-readable output.

!!! tip "Fixes released on several branches"
    For fixes on several branches, combine the reviewed releases with `|` in a single exemption.
    For example, the [eMudhra emSign CA certificate incident](https://discuss.python.org/t/information-for-python-users-regarding-emudhra-emsign-ca-certificate-security-incident/109576) required these Python updates:

    ```shell
    pixi workspace exclude-newer exempt 'python==3.11.18|==3.12.16|==3.13.18|==3.14.10|==3.15.2'
    pixi lock --with-constraint 'python>=3.11.18,<3.12|>=3.12.16,<3.13|>=3.13.18,<3.14|>=3.14.10,<3.15|>=3.15.2'
    ```

### Recommended Workflow For A PyPI Package CVE

The same workflow works for PyPI packages with [`--with-pypi-constraint`](reference/cli/pixi/lock.md#arg---with-pypi-constraint), which takes a [PEP 508](https://peps.python.org/pep-0508/) requirement and acts like a temporary [`[pypi-constraints]`](reference/pixi_manifest.md#pypi-constraints) entry.
Suppose `urllib3` releases before `2.5.0` are affected:

```shell
# 1. Check which environments are affected.
pixi lock --check --with-pypi-constraint 'urllib3>=2.5.0'

# 2. After reviewing the fixed release, let it through the pypi-exclude-newer cutoff.
pixi workspace exclude-newer exempt --pypi urllib3

# 3. Move the affected environments to a fixed release with the smallest possible lock file change.
pixi lock --with-pypi-constraint 'urllib3>=2.5.0'
```

PyPI exemptions only take package names and have no cutoff, so they let every release of the package through, including ones published later.
Remove the exemption with `pixi workspace exclude-newer unexempt --pypi urllib3` once the fixed release is older than your `pypi-exclude-newer` cutoff.

## 4. Treat Package Hooks As Code Execution

Treat `pixi shell`, `pixi run`, `pixi shell-hook`, and any automation around them as code execution boundaries, not just environment setup commands. Conda packages can carry executable hooks in addition to files and metadata. Two especially relevant cases are:

- [`post-link` scripts](reference/pixi_configuration.md#run-post-link-scripts), which run during installation if explicitly enabled;
- [activation scripts](workspace/environment.md#activation), which are run during environment activation.

This is a different class of supply-chain risk from "is this version vulnerable?": package installation or activation itself can become the arbitrary code execution event. Pixi disables `post-link` scripts by default, so package-provided shell or batch scripts are not allowed to run during installation unless you explicitly enable that functionality. Activation scripts are different: they are part of normal conda environment activation and are currently run by default when you use `pixi shell`, `pixi run`, or `pixi shell-hook`. That means a malicious package can execute code at activation time.

!!! tip "Disable activation scripts in Pixi"
    We plan to add an option to disable shell activation scripts and allow JSON-style activations only. Track progress in [pixi#4889](https://github.com/prefix-dev/pixi/issues/4889).

This also affects `direnv` integrations, which run `pixi shell-hook` automatically when you enter a directory. Without an approval step, a `git pull` or a branch switch that introduces a package with a malicious activation script, or a malicious `[activation]` section in the manifest, can trigger arbitrary code execution as soon as you `cd` into the workspace.

!!! warning "Resolution itself can execute code"
    Code execution is not limited to installation and activation. Commands that only resolve dependencies, such as `pixi lock`, `pixi install`, and `pixi update` (even with `--no-install`), can also lead to arbitrary code execution. To resolve a workspace that contains source dependencies, Pixi has to invoke the package's build backend, which is itself arbitrary code that can be malicious. Only run these commands on projects you trust, or inside a sandbox.

Keep `post-link` scripts disabled unless you have a concrete package that requires them and you have reviewed that behavior.

If you use `direnv`, use [`layout pixi`](integration/third_party/direnv.md). It guards the manifest and `pixi.lock` with [`require_allowed`](https://direnv.net/man/direnv-stdlib.1.html#coderequireallowed-ltpathgt-ltpathgt-code), so any change to them requires a fresh `direnv allow` before the environment is activated again. Review the diff before you approve it. If your manifest references activation scripts from your repository, guard them as well:

```shell title=".envrc"
require_allowed scripts/activate.sh
layout pixi
```

## 5. Scan The Installed Environment Directly

For CVE analysis today, our preferred workflow is to scan the installed Pixi-managed environment directly with [Syft](https://github.com/anchore/syft) and a vulnerability scanner such as [Grype](https://github.com/anchore/grype). The goal here is narrow: find known-vulnerable software that is actually present in the environment you built, including transitive dependencies and ecosystem-specific packages that may never appear clearly in `pixi.toml`. This improves visibility into what is really on disk, which is what your security tooling ultimately needs to analyze.

This does not protect against every supply-chain problem. It does not stop a malicious package from being installed, verify package provenance, or catch issues that are not yet in the scanner's advisory data. It is also limited by ecosystem matching quality. That matters for conda in particular, because cross-ecosystem CVE matching is still improving. Today, scanning the installed filesystem is often the most practical workaround: instead of asking "what did I intend to install?", you ask "what ended up in this environment?"

In practice, that means scanning the concrete environment directory, usually in CI or as part of release review, and generating a portable SBOM only when you need to archive or share the inventory. We recommend enabling the conda and auditable Rust catalogers explicitly so the behavior stays consistent across different scan targets:

```bash
syft .pixi/envs/default \
  --select-catalogers=+conda-meta-cataloger,+cargo-auditable-binary-cataloger \
  --output syft-json=syft-output.json
```

That output can then be fed to Grype for CVE scanning:

```bash
grype syft-output.json
```

Syft will detect conda packages from `conda-meta` when scanning a filesystem location like `.pixi/envs/default`, but it does not always do so by default when scanning a container image that contains a conda environment. Passing the catalogers explicitly avoids that surprise.

If you want to continue straight into vulnerability analysis, prefer feeding Syft's own output into your scanner instead of converting through CycloneDX first. In practice, format conversion can lose information, and scanning a CycloneDX export can produce different results from scanning Syft's native output directly.

For conda packages specifically, Syft currently tends to emit CPEs but not PURLs. That means Grype may need to be configured to match on CPEs if you want useful conda vulnerability results.

!!! tip ""
    If you only want to scan your environment for CVEs, you can also run `grype .pixi/envs/default` directly.

Run these scans on a recurring schedule in CI, not only on pull requests. Advisories can be published at any time, so a periodic scan (e.g. a daily or weekly cron job) is needed to catch vulnerabilities in dependencies that have not changed recently.

For Rust packages on conda-forge, building with `cargo-auditable` remains the current recommendation because it makes those shadow dependencies visible to downstream scanning tools. See the conda-forge [Rust packaging guide](https://conda-forge.org/docs/maintainer/example_recipes/rust) or the [conda-forge agent skill](https://prefix.dev/channels/skill-forge/packages/agent-skill-conda-forge) for the recommended recipe pattern.

## 6. Add Attestations When Publishing Your Own Artifacts

If you publish packages that others consume, generate attestations in CI by default and document how your consumers should verify them. Pixi supports Sigstore-based attestations when publishing packages to [prefix.dev](https://prefix.dev). Attestations are cryptographically signed metadata about your package, and Pixi and Rattler-Build generate build provenance attestations that encode information about how and by whom a package was built. This is especially valuable when you operate your own channel or publish internal packages.

You can generate attestations directly during publish or upload an existing attestation in CI.

For more background on Sigstore attestations in the conda ecosystem, see the [Rattler-Build Sigstore documentation](https://rattler-build.prefix.dev/latest/sigstore/).

For example:

```bash
pixi publish --target-channel https://prefix.dev/<channel-name> --generate-attestation
```

When using the lower-level upload command for prefix.dev, Pixi can also upload an existing attestation or generate one during CI:

```bash
pixi upload prefix --channel <channel-name> --generate-attestation dist/*.conda
```

Consumers can then validate those attestations with Sigstore tooling. For example, with the GitHub CLI:

```bash
gh attestation verify my-package-0.1.0-h123_0.conda \
  --owner my-org \
  --predicate-type "https://schemas.conda.org/attestations-publish-1.schema.json"
```

Or with `cosign`:

```bash
cosign verify-blob \
  --certificate-identity-regexp "https://github.com/my-org/.*" \
  --certificate-oidc-issuer "https://token.actions.githubusercontent.com" \
  my-package-0.1.0-h123_0.conda
```

One example of a channel that already uses package signing extensively is the [github-releases](https://prefix.dev/channels/github-releases) channel on prefix.dev (GitHub: [hunger/octoconda](https://github.com/hunger/octoconda)).

!!! note ""
    We are actively working on adding package signing to conda-forge, the most popular Conda channel.

!!! tip "Serving Sigstore Attestations in Conda Channels"
    This is part of the broader conda ecosystem work to standardize attestation and signing. The current attestation work is captured in [CEP 27](https://conda.org/learn/ceps/cep-0027/), and broader package signing and Sigstore-serving work is still evolving in the ecosystem. We are also working on a proposal for serving this information on prefix.dev in [conda/ceps#142](https://github.com/conda/ceps/pull/142).

## Auditing For Vulnerabilities

[`pixi audit`](reference/cli/pixi/audit/index.md) checks the packages in the workspace lock file against known vulnerabilities: conda-forge packages with [Basilisk](https://basilisk.prefix.dev) and PyPI packages with [OSV](https://osv.dev).
It reads the existing `pixi.lock` and never solves or installs; without a lock file it fails.

!!! warning "Only `pixi.lock` is audited"
    `pixi audit` knows nothing about other package managers in the workspace.
    Dependencies locked in `Cargo.lock`, `package-lock.json`, `uv.lock`, or similar files are not audited, nor is software vendored into a package.
    Use the auditing tools of those ecosystems, such as `cargo audit`, alongside `pixi audit`.

```shell
pixi audit
pixi audit --full
pixi audit --environment prod --platform linux-64
pixi audit --sarif > pixi-audit.sarif
```

The report goes to stdout: a preview of the most important vulnerabilities by default, every vulnerability with `--full`, JSON with `--json`, or SARIF for GitHub code scanning with `--sarif`.
JSON and SARIF reports are always complete.
Diagnostics and progress go to stderr; on GitHub Actions, findings are also printed there as workflow annotations.
`pixi audit` exits with 1 when a vulnerability fails the policy, or when the audit is incomplete or cannot run.

### Reading the report

The report starts with the audited lock file and the policy, and ends with the suggested commands and the result.
Each entry is one vulnerability: a CVE, or an advisory ID when no CVE exists.
A CVE that affects several packages, environments, or platforms appears once, with its affected packages and their locked versions.
Vulnerabilities that fail the policy are marked with `✘`.

EPSS percentile
:   The [EPSS](https://www.first.org/epss/) (Exploit Prediction Scoring System) percentile ranks the predicted probability that a CVE is exploited in the next 30 days among all CVEs that EPSS scores.
    A percentile of 95 means the CVE is predicted more likely to be exploited than 95% of scored CVEs.
    It is neither the impact or severity of the vulnerability nor the probability that your project is exploited, and a low percentile does not mean safe.
    Unknown means EPSS has no score, for example for advisories without a CVE.

Exploited in the wild
:   The CVE is listed in CISA's [Known Exploited Vulnerabilities](https://www.cisa.gov/known-exploited-vulnerabilities-catalog) (KEV) catalog.

Order and preview
:   Known exploited vulnerabilities come first, then the highest percentile; Unknown comes last.
    Every failing vulnerability is shown. Other vulnerabilities fill the preview up to ten, and long package lists are collapsed.
    Hidden entries count toward the result like shown ones.

Installed and Fix
:   Each affected package is listed with its installed version from the lock file and the lowest fixed release newer than it, which is the fix on its own release branch.
    Unknown: no newer fixed release is known in the package's own ecosystem; a fix may exist upstream or in another ecosystem, which pixi cannot install.
    A reported fix does not mean the manifest allows the upgrade.

### Coverage

Only packages whose public identity is known are audited: conda packages from conda-forge on `conda.anaconda.org` or `prefix.dev`, and PyPI wheels from `files.pythonhosted.org`.
Other channels, private mirrors and indexes, and Git or path dependencies are listed as not audited. They do not fail the audit, but they are not known to be safe either.

Every vulnerability lookup must succeed, including fetching each referenced advisory; otherwise the audit fails instead of reporting a partial result. Withdrawn advisories are skipped. Offline, the vulnerability databases cannot be queried, so an audit of packages that need a lookup fails without contacting the network.
For conda-forge, Pixi uses only Basilisk. A missing EPSS score is shown as `Unknown`, and a missing KEV entry means Basilisk does not report known exploitation.
Only PyPI findings with a CVE trigger direct requests to FIRST for EPSS scores and to CISA for the KEV catalog.
If the same CVE has different scores in the two sources, the report shows the higher percentile. Pixi checks the policy against each package's own source.
If a required lookup fails, the report shows what is available, names the missing feed, and the audit fails as incomplete.
A passing audit means the policy passes against the available advisory data, not that the packages are free of unknown vulnerabilities.

### Policy

The policy lives in `[workspace.audit]` of `pixi.toml`, or `[tool.pixi.workspace.audit]` of `pyproject.toml`:

```toml
[workspace.audit]
fail-on-percentile = 95
accept-until-fixed = [
  { id = "CVE-2026-55200", package = "libssh2", ecosystem = "conda-forge", reason = "only used in the offline build environment" },
]
accept-even-if-fixed = [
  { id = "CVE-2026-1234", package = "openssl", reason = "not reachable", expired-at = "2026-12-01" },
  { package = "vendored-thing", reason = "only used for its data files" },
]
```

- The audit fails for known exploited vulnerabilities, and for vulnerabilities at or above the EPSS percentile of `fail-on-percentile` or `--fail-on-percentile`. Vulnerabilities with an unknown percentile only warn. `--warn-only-ecosystem` reports an ecosystem without failing the audit.
- The default of 90 is a choice favoring broader review, not a proven safety boundary.
- `accept-until-fixed` entries must name an advisory id or alias. They stop applying as soon as a fixed release newer than the locked version is reported in the package's own ecosystem; a release only upstream, in another ecosystem, or on an older release branch does not end them.
- `accept-even-if-fixed` entries name an advisory id or alias, a `package`, or both. They keep applying after a fix is released.
- Both lists can be limited by `ecosystem` (`conda-forge` or `PyPI`), `version`, or `up-to-version`. `reason` documents a rule, and `expired-at` (`YYYY-MM-DD`) is the last day, in UTC, on which it applies. Expired rules and rules that match nothing produce warnings.
- Accepted vulnerabilities remain visible in the report but no longer fail the audit.

Review failing vulnerabilities without a known fix, and record the accepted risks, with [`pixi audit accept`](reference/cli/pixi/audit/accept.md).

!!! warning "The result can change without changes to the workspace"
    EPSS publishes new scores every day, and a percentile is relative to all other CVEs.
    A vulnerability can therefore cross `fail-on-percentile`, and new advisories or KEV entries can appear, while `pixi.lock` stays the same.
    An audit in CI can start to fail on an unchanged lock file; that is the point of running it on a schedule, but it means a failing audit is not necessarily caused by the latest commit.

### Fixing vulnerabilities

[`pixi audit fix`](reference/cli/pixi/audit/fix.md) updates the lock file to fixed releases where it can, then audits the result before writing anything.

Unlike [`pixi update`](reference/cli/pixi/update.md), which moves packages to the newest versions the manifest allows without looking at vulnerabilities, `pixi audit fix` only moves the affected packages, and only out of the versions their advisories affect:

- It derives temporary constraints that exclude the affected versions, starting at a fixed release newer than the locked version in the package's own ecosystem, and solves with them like [`pixi lock --with-constraint`](reference/cli/pixi/lock.md). Locked packages remain preferences, so unrelated packages only change when the solve requires it.
- Fixes that cannot be solved are left out, and the others are still applied. When the solve fails, the fixes the solver names as unsatisfiable are dropped and the solve is retried with the rest, up to five times. Each fix left out is listed with the reason, for example a conflict with another requirement in a given environment.
- If the fixed releases of a conda package are newer than the [`exclude-newer`](reference/pixi_manifest.md#exclude-newer-optional) cutoff, `pixi audit fix` prints the [`pixi workspace exclude-newer exempt`](reference/cli/pixi/workspace/exclude-newer/exempt.md) command that lets them through. Review the release before running it, then run `pixi audit fix` again. Exemptions are never added automatically.
- By default it neither edits the manifest nor installs anything; run `pixi install` afterwards. If manifest requirements block a fix, `--upgrade` may change them, starting with the affected direct dependencies and then trying a broader upgrade. Add `--dry-run` (`-n`) to preview both files.
- It attempts every available fix, also below the threshold and for unknown percentiles. `--min-percentile` limits it to percentiles of at least that value and known exploited vulnerabilities.
- The updated lock file is written only when it is audited completely, resolves at least one vulnerability, keeps every package audited, adds no vulnerability that fails the policy, and leaves fewer vulnerabilities overall. An update may therefore trade several vulnerabilities for one below the threshold; the added ones are listed as warnings.
- The constraints are not saved. A later unconstrained solve can select an affected release again, so add lasting `[constraints]` or `[pypi-constraints]` where needed.

When no fix exists, mitigate the vulnerability, remove or replace the package, or accept the risk with `pixi audit accept`.
`pixi audit fix` detects changes to the manifest or lock file made while it runs, but it cannot stop another process from writing between that check and the replacement.

### Authentication and endpoints

`pixi audit` authenticates with Basilisk through your saved prefix.dev login. If it reports that you are not authorized, log in with:

```shell
pixi auth login prefix.dev
```

This login needs a browser, so in CI set `PIXI_AUDIT_TOKEN` to a Basilisk token instead: a personal API token (`bsk_…`) or an organization service token (`bsks_…`).
It takes priority over the saved login.
Tokens saved with `pixi auth login prefix.dev --token` or `--workload-identity` are for prefix.dev channels, so `pixi audit` does not send them.

Credentials are only sent to `https://api.basilisk.prefix.dev`. Redirects are not followed, and a custom `PIXI_AUDIT_BASILISK_URL`, OSV, and the threat feeds never receive them.

| Variable | Default |
| --- | --- |
| `PIXI_AUDIT_TOKEN` | Unset |
| `PIXI_AUDIT_BASILISK_URL` | `https://api.basilisk.prefix.dev` |
| `PIXI_AUDIT_OSV_URL` | `https://api.osv.dev` |
| `PIXI_AUDIT_EPSS_BASE_URL` | `https://api.first.org` |
| `PIXI_AUDIT_KEV_URL` | `https://www.cisa.gov/sites/default/files/feeds/known_exploited_vulnerabilities.json` |

EPSS and KEV responses are cached in the [`audit` cache](reference/pixi_configuration.md#cache-kinds).

### Migrating from the `pixi-audit` extension

`pixi audit` replaces the standalone `pixi-audit` extension. Remove the extension, for example with `pixi global uninstall pixi-audit`, and adjust the following:

- Move `[tool.pixi-audit]` to `[workspace.audit]`. Unknown keys are rejected.
- `ignore-unfixed` and `--ignore-unfixed` are gone. List each accepted advisory in `ignore-until-fixed` instead; package-only until-fixed rules are not supported.
- Until-fixed rules now only end when a fixed release newer than the locked version is reported in the package's own ecosystem.
- `pixi audit` audits the workspace lock file; it no longer accepts a lock file path. Select the workspace with `--manifest-path`.
- `--fix` is now `pixi audit fix`. It edits the manifest only with `--upgrade`, and it does not accept `--environment` or `--platform`.
- `ignore` and `ignore-until-fixed` are now `accept-even-if-fixed` and `accept-until-fixed`, and `fail-on` is replaced by `fail-on-percentile`.
- `--format json` and `--format sarif` are now `--json` and `--sarif`.
- Errors exit with 1 instead of 2, and the JSON and SARIF output changed shape.

## Current Gaps And Practical Recommendation

Cross-ecosystem vulnerability matching for conda packages is still improving.

We are currently working on a PURL-related Conda Enhancement Proposal, [conda/ceps#63](https://github.com/conda/ceps/pull/63), that will make it easier to match conda-installed software against CVEs that are tracked in other ecosystems like PyPI. Until that work is standardized and widely implemented, direct scans of the already-installed environment with tools like Syft and Grype remain the most practical workaround.

For a broader view of the conda ecosystem work around regulatory readiness, SBOMs, CVE mapping, and auditable Rust binaries, see QuantCo's post, [Making the conda(-forge) ecosystem ready for cybersecurity regulations](https://tech.quantco.com/blog/conda-regulation-support).

If you want a conservative default posture, we recommend:

- commit and review `pixi.lock`;
- use `exclude-newer` for public channels;
- selectively bypass the delay only for trusted or urgent fixes;
- run `pixi audit` in CI and update or override dependencies when advisories land;
- scan the installed environment with Syft and your vulnerability scanner;
- generate attestations for packages you publish;
- use `layout pixi` if you activate environments automatically with `direnv`.
