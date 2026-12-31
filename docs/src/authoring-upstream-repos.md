# Authoring Upstream Repositories

This guide explains how to create and maintain upstream repositories that other projects can inherit from using common-repo.

## What is an Upstream Repository?

An **upstream repository** contains configuration files, templates, and standards that other repositories (consumers) can inherit—essentially a library of reusable project configurations.

**Upstream repository** vs **consumer repository**:

| Aspect | Upstream Repository | Consumer Repository |
|--------|-------------------|---------------------|
| Purpose | Provides files for others to inherit | Uses files from upstream repos |
| Audience | Maintainers of shared standards | Individual projects |
| Config file | Optional `.common-repo.yaml` | Required `.common-repo.yaml` |
| Versioning | Semantic versioning with Git tags | References upstream repo versions |
| Can also consume | Yes, via `self:` blocks (local-only) | Yes, directly via `repo:` |

**Common use cases for upstream repositories:**

- Organization-wide coding standards (linting, formatting rules)
- CI/CD workflow templates (GitHub Actions, GitLab CI)
- Project scaffolding and boilerplate
- Security policies and configurations
- Documentation templates

## Getting Started

### Minimal Upstream Repository Structure

A upstream repository can be as simple as a directory with files to share:

```
my-upstream-repo/
├── .github/
│   └── workflows/
│       └── ci.yml
├── .pre-commit-config.yaml
└── README.md
```

No special configuration is required. Consumers reference your repository directly:

```yaml
# Consumer's .common-repo.yaml
- repo:
    url: https://github.com/your-org/my-upstream-repo
    ref: v1.0.0
```

### Optional: Configuration in Upstream Repos

Upstream repositories can include their own `.common-repo.yaml` to inherit from other upstreams, creating an inheritance chain:

```
org-base/          # Base standards
  └── rust-base/   # Rust-specific (inherits org-base)
      └── my-app/  # Consumer (inherits rust-base)
```

### Using `self:` for Local Consumption

An upstream repo often needs to consume tooling from *its own* upstreams — CI config, pre-commit hooks, release automation — without leaking those files to the repos that consume it. The `self:` operator solves this.

Operations inside a `self:` block run in an isolated pipeline. Their output is written to the local working directory but never enters the composite filesystem that consumers see. This lets a single `.common-repo.yaml` define both what the repo provides (its source API) and what it consumes locally.

When a config has one or more `self:` blocks, `apply` writes only the `self:` output to the working directory. The top-level operations define the source API for consumers; their output is not written locally. Files that earlier versions wrote to the working directory from top-level operations are not removed by `apply`; delete them by hand if they are no longer wanted. An upstream that wants its own `src/**` files in its working directory must include them inside `self:`, as `common-repo/upstream` does:

```yaml
# .common-repo.yaml for an upstream repo

# Local consumption — apply this repo's own files and pull tooling
# for this repo's own use. Consumers never see these operations.
- self:
    - include:
        - "src/**"
    - rename:
        - from: "^src/(.*)$"
          to: "$1"
    - repo:            # later operations win on shared paths
        url: https://github.com/org/ci-tooling
        ref: v2.0.0
    - exclude:
        - ".releaserc.yaml"

# Source API — what consumers inherit; not written to this repo's working directory
- include:
    - "src/**"         # matches dotfiles under src/ too
- rename:
    - from: "^src/(.*)$"
      to: "$1"
```

Without `self:`, this repo would need a separate mechanism to pull its own tooling, or its consumers would inherit the CI tooling files unintentionally.

**Key points:**

- `self:` blocks are stripped when a consumer inherits from this repo — consumers never see them
- Any operator can appear inside `self:` (repo, include, exclude, rename, merge operators, etc.)
- A `self:` block populates its composite filesystem through `include` (which pulls matching files from the local working directory) and/or `repo:` — without one of these, `exclude`/`rename` have nothing to operate on
- Multiple `self:` blocks are allowed; each runs as an independent pipeline
- `self:` blocks cannot be nested
- The source pipeline builds the source composite in memory first. When a `self:` block is present, this composite is not written to disk. Each `self:` block then runs as an independent pipeline invocation and loads the working directory as it is on disk. When `apply` writes to the working directory (the default), this includes the output of earlier `self:` blocks. With `--output`, `diff`, or `ls`, it does not.
- `diff` compares the working directory against the files that `apply` would write (the `self:` output when a `self:` block is present); `ls` lists the source composite

See the [Configuration Reference](configuration.md#self---local-only-operations) for the full operator specification.

## Upstream-Declared File Filtering

Upstream repositories can define their "public API" by specifying which files are exposed to consumers. This is useful when a repository contains internal files that should not be inherited.

### Filtering Operations in Upstream Repos

Upstream repos can use these operations to control which files consumers receive:

| Operation | Purpose |
|-----------|---------|
| `include` | Allowlist of files to expose (all others excluded) |
| `exclude` | Blocklist of files to hide (all others included) |
| `rename` | Transform file paths before consumers see them |

### Example: Exposing Only Public Files

An upstream repo with internal test fixtures that should not be inherited:

```yaml
# Upstream repo: .common-repo.yaml
- include:
    patterns:
      - "templates/**"
      - "configs/**"
      - ".github/**"
# Internal test fixtures, scripts, and docs are NOT exposed
```

Consumers automatically receive only the declared public files.

### Example: Hiding Internal Files

An upstream repo that exposes everything except internal directories:

```yaml
# Upstream repo: .common-repo.yaml
- exclude:
    patterns:
      - "internal/**"
      - "scripts/dev-*.sh"
      - ".internal-*"
```

### Example: Renaming Template Files

An upstream repo that provides templates with a different naming convention:

```yaml
# Upstream repo: .common-repo.yaml
- rename:
    - from: "templates/(.*)\\.template"
      to: "$1"
```

This transforms `templates/config.yaml.template` to `config.yaml` in consumers.

### Operation Order

Operations are applied in this order:

1. **Upstream filtering** (include/exclude/rename from upstream's config)
2. **Upstream merge declarations** (deferred merge operations)
3. **Consumer's with: clause** (further filtering/transforms by consumer)

This ensures upstream repos control their exposed files, while consumers can further filter (but not expand) what they receive.

### Config File Auto-Exclusion

Upstream repository config files (`.common-repo.yaml` and `.commonrepo.yaml`) are automatically excluded and never copied to consumers. This prevents upstream configs from overwriting consumer configs.

## Upstream-Declared Merge Behavior

By default, files from upstream repositories overwrite files in consumer repositories. Upstream repos can declare `if-exists: preserve` on `include:` operators so consumers automatically keep their local version of a file without needing to fork or add an override in their own config. However, upstream authors often know best how their files should integrate. The **defer** mechanism allows upstream repos to declare merge behavior that automatically applies when consumers inherit from them.

### When to Use Upstream-Declared Merges

Use upstream-declared merges when:

- Your upstream provides partial content meant to augment consumer files (e.g., additional CLAUDE.md rules)
- Files need intelligent merging rather than overwriting (e.g., shared dependencies in Cargo.toml)
- You want to reduce boilerplate in consumer configurations

### Two Syntax Forms

**1. `auto-merge` - When source and destination have the same filename (most common):**

```yaml
# Upstream repo: .common-repo.yaml
- markdown:
    auto-merge: CLAUDE.md
    section: "## Inherited Rules"
    append: true
```

This is shorthand for: source=CLAUDE.md, dest=CLAUDE.md, defer=true.

**2. `defer: true` - When source and destination paths differ:**

```yaml
# Upstream repo: .common-repo.yaml
- yaml:
    source: config/labels.yaml
    dest: kubernetes.yaml
    path: metadata.labels
    defer: true
```

### Example: Sharing CLAUDE.md Rules

An organization wants all repos to inherit coding guidelines:

```yaml
# Upstream repo: org-standards/.common-repo.yaml
- markdown:
    auto-merge: CLAUDE.md
    section: "## Organization Standards"
    append: true
    create-section: true
```

Consumer repos automatically get merged CLAUDE.md content:

```yaml
# Consumer repo: .common-repo.yaml
- repo:
    url: https://github.com/org/org-standards
    ref: v1.0.0
# No 'with:' clause needed - CLAUDE.md merges automatically
```

### Example: Sharing Dependencies

A base Rust configuration shares common dependencies:

```yaml
# Upstream repo: rust-base/.common-repo.yaml
- toml:
    auto-merge: Cargo.toml
    path: dependencies
```

Consumers inherit the base dependencies merged into their Cargo.toml.

### Choosing an Array Mode for Files You Revise

If an auto-merged file contains lists whose entries you edit over time —
workflow `steps`, pre-commit `repos` or `hooks` — use `merge_by_key`, not
`append_unique`. `append_unique` compares whole items, so once you edit a step
the consumer's copy no longer equals yours and the edited step is appended
next to the stale one. Consumers end up running both versions, and `diff`
stays quiet because re-applying is a no-op.

```yaml
# Upstream repo: .common-repo.yaml
- include: ["**"]
- yaml:
    auto-merge: .github/workflows/ci.yaml
    array_mode: merge_by_key
```

`merge_by_key` matches list items on a key field (`name`, then `uses`, then
`id` for YAML/JSON/TOML; attributes for XML) and deep-merges the matched
item in place, so a consumer that applied v1 and then bumps to v2 gets your
current field values while keeping anything it added inside those items (an
extra `with:` entry on your checkout step, an `env:` block on a step you
own). For bare `uses:` steps without a `name:`, `merge_by_key` derives the key
from the action path before `@` so routine SHA bumps update the step in place.
Unnamed steps using the same action pair by array order (with a warning on
updates), so giving every step a `name:` is still recommended — especially in
jobs that use one action more than once. Items the consumer added themselves
are preserved, and so are fields the consumer added inside your items. For
lists keyed by another field, set it explicitly (for example `key: repo` for
pre-commit `repos[]`). See [Array Merge Modes](configuration.md#array-merge-modes)
for the full rules.

New items land at the end of the list by default. To place them next to an
existing keyed item, set `position: {after: <key>}` or
`position: {before: <key>}` on the `merge_by_key` operation; the anchor
matches the same key field as the merge, and a missing anchor falls back to
the end with a warning. See [Array Merge Modes](configuration.md#array-merge-modes).

Matching by key means "this is the same item, bring it up to date", not
"discard it and take the upstream copy" (issue #372): your fields win
conflicts, consumer-only fields inside the item survive, and nested lists
inside the item follow the same array mode. The flip side is that you cannot
remove a field from an item by deleting it from your copy — a consumer that
already applied the old version keeps it, exactly as with mapping keys
elsewhere in the file. Rename or re-key the item to make consumers drop the
old one. Switching an existing `append_unique` merge to `merge_by_key` does
not remove the duplicates it already created: consumers delete the stale
copies by hand once, and later bumps stay clean.

### Unchanged Files Keep Their Bytes

A merge that does not change a file's parsed content does not rewrite it.
Write your files the way a person writes them — header comments, `# v4`
SHA-pin notes on action refs, flow-style `on:` lists, inline tables — and
consumers that have not edited them keep those bytes forever: their first
`apply` copies the file as is, `diff` reports no changes right after, and
every later `apply` leaves it alone.

This also holds through a chain: an intermediate repo's own file at a path
a farther upstream auto-merges stays the intermediate repo's bytes in every
consumer, as long as no tier's merge changes the content.

The guarantee ends the moment a merge does change content: the file is then
rewritten in the operator's canonical format, which drops comments and
flow styles the writers cannot represent. Put documentation you care about
in files consumers receive verbatim (`include:`), and keep auto-merged
files about the merged data.

### Consumer Override

A consumer that wants no part of an upstream's auto-merge for a file
excludes the path. The exclude cancels every inherited declaration for
it, so the deferred merge never runs and the consumer keeps its own
file untouched:

```yaml
# Consumer .common-repo.yaml
- repo:
    url: https://github.com/org/org-standards
    ref: v1.0.0
- exclude: ["CLAUDE.md"]   # we own CLAUDE.md outright
```

A `with: - include:` for the same file does **not** do this: the include
runs, the file is overwritten in the composite, and the upstream's
deferred merge still applies on top of the local copy.

When a consumer specifies merge operations for the same destination file, the consumer's merge operations run after deferred (upstream-declared) merge operations, so consumer parameters take effect last.

### Taking Over a File from Your Upstream

An intermediate that excludes an upstream's file and ships its own copy
at the same path owns that file from then on: the upstream's auto-merge
declaration for the path is cancelled at the exclude and does not reach
your consumers. Your copy propagates as a plain copy unless you declare
your own merge for it — and if you do, your declaration is the nearest
one, so it wins over anything a farther upstream declares for the same
path:

```yaml
# Upstream repo: .common-repo.yaml
- repo:
    url: https://github.com/org/base
    with:
      - exclude: [".github/workflows/ci.yaml"]
- include: ["**"]
- yaml:
    auto-merge: .github/workflows/ci.yaml
    array_mode: merge_by_key
```

Without the `yaml:` declaration your file still propagates — but as a
plain overwrite of whatever your consumers had, with no array mode your
upstream picked for its own stub applied to your file. The same
`with: exclude:` + re-declare shape works for every merge format
(`json`, `toml`, `ini`, `markdown`, `xml`); see
[Declaration Precedence and Cancellation](configuration.md#declaration-precedence-and-cancellation)
for json and xml examples and the exact rules.

### Supported Merge Operators

All merge operators support `defer` and `auto-merge`:

| Operator | Example Use Case |
|----------|------------------|
| `markdown` | Shared CLAUDE.md rules, README sections |
| `yaml` | Kubernetes labels, GitHub Actions workflow steps |
| `json` | package.json dependencies, tsconfig settings |
| `toml` | Cargo.toml dependencies, pyproject.toml settings |
| `ini` | Git config defaults, editor settings |

### Publishing Your First Version

1. **Commit your configuration files** to the repository
2. **Create a Git tag** following semantic versioning:
   ```bash
   git tag v1.0.0
   git push origin v1.0.0
   ```
3. **Consumers can now reference it**:
   ```yaml
   - repo:
       url: https://github.com/your-org/my-upstream-repo
       ref: v1.0.0
   ```

## File Organization

### Repository Root vs Subdirectory

By default, consumers inherit from the repository root. Use the `path` option to expose a subdirectory:

```
my-upstream-repo/
├── templates/
│   ├── rust/          # Rust project templates
│   │   ├── .github/
│   │   └── Cargo.toml
│   └── python/        # Python project templates
│       ├── .github/
│       └── pyproject.toml
└── README.md
```

Consumers select which template to use:

```yaml
# Consumer's .common-repo.yaml
- repo:
    url: https://github.com/your-org/my-upstream-repo
    ref: v1.0.0
    path: templates/rust  # Only inherit from this subdirectory
```

### Organizing Files by Concern

Group related files together to make selective inheritance easier:

```
upstream-repo/
├── ci/                    # CI/CD configurations
│   ├── .github/
│   └── .gitlab-ci.yml
├── quality/               # Code quality tools
│   ├── .pre-commit-config.yaml
│   ├── .editorconfig
│   └── rustfmt.toml
├── security/              # Security configurations
│   ├── .github/dependabot.yml
│   └── SECURITY.md
└── README.md
```

Consumers can pick specific concerns:

```yaml
- repo:
    url: https://github.com/your-org/upstream-repo
    ref: v1.0.0
    with:
      - include: ["ci/**", "quality/**"]
```

### Dotfiles and Hidden Files

Broad `include` patterns match dotfiles. `**/*` matches `.gitignore` and files inside hidden directories such as `.github/workflows/ci.yml`, so no separate dotfile patterns are needed. Structure them naturally in the upstream repo:

```
upstream-repo/
├── .github/
│   ├── workflows/
│   │   └── ci.yml
│   └── dependabot.yml
├── .pre-commit-config.yaml
├── .editorconfig
└── .gitignore
```

Files you typically **should not** include in upstream repos:
- `.git/` directory (automatically excluded)
- `.env` files with secrets
- Local IDE configurations (`.vscode/`, `.idea/`)

## Template Variables

Template variables let consumers customize inherited files.

### Naming Conventions

Use descriptive, lowercase names with underscores:

```yaml
# Good variable names
project_name: my-app
rust_version: "1.75"
org_name: acme-corp
enable_coverage: true

# Avoid
PROJECT: my-app      # Uppercase
proj: my-app         # Abbreviation
projectName: my-app  # CamelCase
```

### Required vs Optional Variables

In a file marked with the `template` operator, reference a variable with the
`__COMMON_REPO__VARNAME__` sentinel, using exactly the name defined in
`template-vars` (matching is case-sensitive):

```yaml
# .github/workflows/ci.yml (in upstream repo, marked as a template)
name: CI

env:
  RUST_VERSION: __COMMON_REPO__rust_version__
  PROJECT_NAME: __COMMON_REPO__project_name__
```

There is no default-value syntax in the sentinel itself, and referencing a
variable that has no value is an error. So:

- **Required** variables are ones only the consumer can supply, such as
  `project_name`. Document them as required (see below).
- **Optional** variables get their default from a `template-vars` block in
  the upstream repo itself, which consumers can override in their own
  `.common-repo.yaml`:

```yaml
# Upstream repo: .common-repo.yaml
- template-vars:
    rust_version: "1.75"  # default; consumers may override
```

### Documenting Variables

Include a README section or separate file listing available variables:

```markdown
## Template Variables

| Variable | Required | Default | Description |
|----------|----------|---------|-------------|
| `project_name` | Yes | - | Name of the project |
| `rust_version` | No | 1.75 | Rust toolchain version |
| `enable_coverage` | No | false | Enable code coverage |
```

### Variable Overrides

Child repos can override variables defined by their parents. A repo's own
`template-vars` always win over inherited values, and when two sibling
`repo:` entries define the same variable the later one wins (see
[Variable Cascading](configuration.md#variable-cascading)):

```yaml
# Consumer's .common-repo.yaml
- template-vars:
    project_name: my-project
    ci_timeout: "30"
```

## Versioning and Releases

### Semantic Versioning

Follow [semantic versioning](https://semver.org/) for upstream repositories:

- **MAJOR** (`v2.0.0`): Breaking changes that require consumer updates
- **MINOR** (`v1.1.0`): New files or features, backward compatible
- **PATCH** (`v1.0.1`): Bug fixes, documentation updates

### When to Bump Versions

| Change Type | Version Bump | Example |
|------------|--------------|---------|
| Removed file that consumers depend on | Major | Deleting `.pre-commit-config.yaml` |
| Renamed template variable | Major | `project_name` → `name` |
| Changed file structure consumers reference | Major | Moving `ci.yml` to new path |
| Added new optional files | Minor | New workflow file |
| Added new template variable with default | Minor | New `enable_feature` variable |
| Fixed bug in configuration | Patch | Corrected YAML syntax |
| Updated documentation | Patch | Clarified usage instructions |

### Git Tagging Guidelines

```bash
# Create an annotated tag with message
git tag -a v1.2.0 -m "Add Python support and coverage workflows"

# Push the tag
git push origin v1.2.0

# List existing tags
git tag -l "v*"
```

Annotated tags (`-a`) are preferred as they include author and date information.

### Changelog Maintenance

Maintain a `CHANGELOG.md` to document changes:

```markdown
# Changelog

## [1.2.0] - 2024-01-15
### Added
- Python project template in `templates/python/`
- Coverage workflow for all language templates

### Changed
- Updated Rust version default to 1.75

## [1.1.0] - 2024-01-01
### Added
- Security policy template
```

## Testing Your Upstream Repository

### Testing Locally

Test your upstream repo against a local consumer before publishing:

```bash
# In consumer repository
cd my-consumer-project

# Reference local upstream repo instead of remote
# Edit .common-repo.yaml temporarily:
# - repo:
#     url: /path/to/local/upstream-repo
#     ref: HEAD

# Or use a file:// URL
# - repo:
#     url: file:///absolute/path/to/upstream-repo
#     ref: HEAD

common-repo ls      # Verify expected files
common-repo diff    # Check for issues
common-repo apply --dry-run
```

### Creating a Test Consumer

Maintain a test consumer repository or directory:

```
upstream-repo/
├── .github/
├── templates/
├── tests/
│   └── test-consumer/    # Test consumer project
│       ├── .common-repo.yaml
│       └── validate.sh
└── README.md
```

The test consumer validates that your upstream repo works correctly:

```yaml
# tests/test-consumer/.common-repo.yaml
- repo:
    url: ../..  # Relative path to upstream repo root
    ref: HEAD
    with:
      - include: ["templates/rust/**"]
```

### CI Testing Strategies

Add CI workflows that validate your upstream repository:

```yaml
# .github/workflows/test.yml
name: Test Upstream Repo

on: [push, pull_request]

jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4

      - name: Install common-repo
        run: cargo install common-repo

      - name: Validate against test consumer
        run: |
          cd tests/test-consumer
          common-repo validate
          common-repo apply --dry-run
```

## Composability

### Designing for Multiple Upstream Inheritance

Consumers often inherit from multiple upstream repositories. Design yours to work alongside others:

```yaml
# Consumer inheriting from multiple upstream repos
- repo:
    url: https://github.com/org/base-standards
    ref: v1.0.0

- repo:
    url: https://github.com/org/rust-config
    ref: v2.0.0

- repo:
    url: https://github.com/org/security-policies
    ref: v1.5.0
```

### Avoiding File Conflicts

When multiple upstream repos provide similar files, conflicts can occur. Strategies to avoid this:

**Use specific subdirectories:**
```
# Instead of:
upstream-repo/
└── ci.yml

# Use:
upstream-repo/
└── .github/workflows/
    └── source-name-ci.yml   # Prefixed to avoid conflicts
```

**Document file ownership:**
```markdown
## Files Provided

This upstream repository provides:
- `.github/workflows/lint.yml` - Linting workflow
- `.github/workflows/test.yml` - Test workflow

If you inherit from other upstream repos, ensure they don't provide the same files,
or use `exclude` to skip conflicting files.
```

### Namespace Considerations

Consider prefixing files with your upstream repo's purpose:

```
org-security/
└── .github/
    └── workflows/
        └── security-scan.yml   # Clear ownership

org-quality/
└── .github/
    └── workflows/
        └── quality-lint.yml    # No conflict with security-scan.yml
```

## What to Include and Exclude

### Good Candidates for Upstream Repos

| File Type | Examples | Why Share |
|-----------|----------|-----------|
| CI/CD workflows | `.github/workflows/`, `.gitlab-ci.yml` | Standardize build/test/deploy |
| Code quality | `.pre-commit-config.yaml`, `rustfmt.toml` | Consistent formatting |
| Editor configs | `.editorconfig`, `.vscode/settings.json` | Shared development experience |
| Security | `SECURITY.md`, `dependabot.yml` | Org-wide security policies |
| Documentation templates | `CONTRIBUTING.md`, issue templates | Consistent contributor experience |
| Build configurations | `Cargo.toml` fragments, `tsconfig.json` | Shared build settings |

### What to Avoid

**Do not include:**

- **Secrets or credentials**: API keys, tokens, passwords
- **Environment-specific paths**: `/Users/yourname/...`
- **Large binary files**: Images, compiled artifacts
- **Generated files**: `target/`, `node_modules/`, `dist/`
- **Personal IDE settings**: User-specific configurations
- **Repository-specific data**: Git history, issues, PRs

### Handling Sensitive Data

If your templates reference secrets, use placeholders:

```yaml
# Good: Reference secrets by name
env:
  API_KEY: ${{ secrets.API_KEY }}

# Bad: Never include actual secrets
env:
  API_KEY: sk-1234567890abcdef
```

Document required secrets in your README:

```markdown
## Required Secrets

Consumers must configure these repository secrets:

| Secret | Description |
|--------|-------------|
| `API_KEY` | API key for external service |
| `DEPLOY_TOKEN` | Token for deployment |
```

## Next Steps

- [Configuration Reference](configuration.md) - All operators for consumers
- [Recipes](recipes.md) - Common inheritance patterns
- [Troubleshooting](troubleshooting.md) - Common issues and solutions
