# Available Upstreams

The [common-repo GitHub organization](https://github.com/common-repo) publishes
upstreams for common development tasks. Choose the ones that fit your project.
Each repository's README explains what it distributes and any prerequisites;
its releases page lists the tags you can pin in your configuration.

| Upstream | What it provides | Releases |
|----------|------------------|----------|
| [upstream](https://github.com/common-repo/upstream) | Shared tooling for upstream authors: reusable CI, Cocogitto configuration, release automation and commit checks through its dependencies. | [Tags and releases](https://github.com/common-repo/upstream/releases) |
| [pre-commit](https://github.com/common-repo/pre-commit) | Baseline pre-commit hooks and GitHub Actions workflow. | [Tags and releases](https://github.com/common-repo/pre-commit/releases) |
| [conventional-commits](https://github.com/common-repo/conventional-commits) | Conventional commit enforcement workflow and commit-message hook; inherits pre-commit. | [Tags and releases](https://github.com/common-repo/conventional-commits/releases) |
| [semantic-release](https://github.com/common-repo/semantic-release) | Cocogitto-based release automation, including CI and release workflows, GitHub App template variables and conventional commit checks through its dependencies. | [Tags and releases](https://github.com/common-repo/semantic-release/releases) |
| [scripts-to-rule-them-all](https://github.com/common-repo/scripts-to-rule-them-all) | A runner for plug-in shell functions and seven script entry points: bootstrap, setup, update, test, cibuild, server and console. | [Tags and releases](https://github.com/common-repo/scripts-to-rule-them-all/releases) |
| [mise](https://github.com/common-repo/mise) | Installs dev tools declared in mise configuration through a bootstrap drop-in; provides an opt-in CI fragment and inherits the scripts runner. | [Tags and releases](https://github.com/common-repo/mise/releases) |
| [renovate](https://github.com/common-repo/renovate) | Self-hosted Renovate workflow that proposes upstream ref updates and regenerates managed files in the same PR. | [Tags and releases](https://github.com/common-repo/renovate/releases) |
| [validate](https://github.com/common-repo/validate) | A read-only workflow checking common-repo configuration and managed-file drift without replacing custom build or test CI. | [Tags and releases](https://github.com/common-repo/validate/releases) |

## Combining upstreams

Dependencies can arrive transitively: for example, semantic-release includes
conventional-commits, which in turn includes pre-commit. Check the selected
release's README and configuration before adding these separately.

The specialized upstream repositories also consume the base `upstream` template
inside their `self:` blocks for their own development tooling. Those local-only
operations are not propagated to downstream consumers. Each repository is a
working example of the conventions in
[Authoring Upstream Repositories](authoring-upstream-repos.md). The
[common-repo tool's own configuration](https://github.com/common-repo/common-repo/blob/main/.common-repo.yaml)
shows a consuming project using semantic-release.

To get started, choose a published tag, configure the upstream as described in
[Getting Started](getting-started.md), and inspect `common-repo diff` before
applying. Review workflow changes before committing generated files.

## Other organization repositories

These public repositories have different purposes; they are not sources to
inherit with a `repo:` entry:

- [setup-common-repo](https://github.com/common-repo/setup-common-repo): GitHub Action
  for installing the CLI (see [GitHub Actions](github-actions.md)).
- [homebrew-tap](https://github.com/common-repo/homebrew-tap): Homebrew tap for the CLI.
- [common-repo-v1](https://github.com/common-repo/common-repo-v1): legacy version of the tool.
