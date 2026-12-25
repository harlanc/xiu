# Automated releases

Releases are managed by [`release-plz`](https://release-plz.dev/) via a **Release PR → Merge** workflow, while `.github/workflows/release.yml` builds cross-platform binaries, publishes the GitHub Release, and pushes multi-architecture Docker images.

## How a release works

1. **Develop and merge into `master` as usual.**
   Every push to `master` runs `.github/workflows/release-plz.yml`:
   - `release-plz-release` checks whether any crate version in `Cargo.toml` is newer than what is published on crates.io (a fast no-op for ordinary commits).
   - `release-plz-pr` inspects commits since the last release, bumps affected crate versions (and their internal `[workspace.dependencies]` entries in the root `Cargo.toml`), updates each affected crate's `CHANGELOG.md`, and opens or updates a single **Release PR**.
2. **Review and merge the Release PR.**
   - Review the version bumps and generated `CHANGELOG.md` entries directly in the PR.
   - If you want a specific version (for example `0.16.0` instead of `0.15.1`), edit the version in `Cargo.toml` / `application/xiu/Cargo.toml` on the Release PR branch before merging.
3. **Merge triggers publication automatically.**
   - Merging the Release PR pushes to `master`, causing `release-plz-release` to publish all updated crates to crates.io in dependency order and create git tags:
     - Sub-crates receive `<crate>-vX.Y.Z` tags (which do not trigger `release.yml`).
     - `xiu` receives the formal `vX.Y.Z` tag (configured in `release-plz.toml`).
   - Because `release-plz.yml` uses `RELEASE_BOT_TOKEN`, the `vX.Y.Z` tag automatically triggers `.github/workflows/release.yml`, which builds binaries, creates the GitHub Release from `application/xiu/CHANGELOG.md`, and pushes Docker Hub images.

## Single-track Cargo workspace

All workspace crates use a single `Cargo.toml` for both local development and publishing:

- Internal crate dependencies are declared once in the root `Cargo.toml` under `[workspace.dependencies]` with both `version` and `path` (Cargo uses `path` locally and strips `path` when publishing to crates.io).
- Shared package metadata (`authors`, `repository`, `license`) lives under `[workspace.package]`.
- Internal non-published crates (such as `application/http-server`) set `publish = false` in their `Cargo.toml` and `release = false` in `release-plz.toml`.

## Required repository configuration

Configure the protected GitHub Environment `crates-publish` with these secrets:

- `CARGO_REGISTRY_TOKEN`: crates.io token with publish permission.
- `RELEASE_BOT_TOKEN`: a GitHub App installation token or fine-grained PAT limited to this repository, with **Contents: Read and write** and **Pull requests: Read and write**. Used by `release-plz` so that Release PRs trigger CI and the `vX.Y.Z` tag triggers `release.yml`.
- `ACCESS_TOKEN`: token with repository contents write permission, used by `release.yml` to upload GitHub Release assets.
- `DOCKERHUB_USERNAME` and `DOCKERHUB_TOKEN`: Docker Hub credentials used by `release.yml` to publish multi-architecture images.

## Adding a publishable crate

1. Add the crate path to `[workspace].members` in the root `Cargo.toml`.
2. If other workspace crates depend on it, add `<crate> = { version = "0.1.0", path = "..." }` under `[workspace.dependencies]` in the root `Cargo.toml` and reference it with `{ workspace = true }`.
3. Include `description`, `readme = "README.md"`, `authors.workspace = true`, `repository.workspace = true`, and `license.workspace = true` in the crate's `Cargo.toml`, and add a `README.md` in the crate directory. `release-plz` will create `CHANGELOG.md` automatically on its first release.

## Release Checklist (Repo & Official Docs Site)

Before or right after cutting a new `vX.Y.Z` release, verify these items across `xiu` and the official documentation repo (`harlanc.github.io`):

### In `xiu`
- [ ] Sync `README.md`, `README_CN.md`, and `application/xiu/README.md` (feature list, CLI `-h` output, and embedded `config.toml` example matching `application/xiu/src/config/examples/config.toml`).
- [ ] Update affected sub-crate `README.md` files (new features, code examples, and `[dependencies]` version snippets).
- [ ] Confirm `cargo check --workspace --locked --all-targets`, `cargo check --workspace --no-default-features`, `cargo clippy --workspace --all-targets`, and `cargo test --workspace --locked` pass.

### In `harlanc.github.io` (Official Docs)
- [ ] **`docusaurus.config.js`** (`themeConfig.announcementBar`): update **both** `id` (e.g. `xiu_v0_18_0` so dismissed banners re-appear) and `content` (release link + highlight summary).
- [ ] **`src/hooks/useLatestRelease.js`**: update `FALLBACK_RELEASE.version` and `FALLBACK_RELEASE.url` to the new `vX.Y.Z` tag.
- [ ] **`i18n/zh-cn/docusaurus-plugin-content-docs/current.json`**: update `version.label.message` to `vX.Y.Z`.
- [ ] Sync EN (`docs/docs/`) and ZH-CN (`i18n/zh-cn/docusaurus-plugin-content-docs/current/docs/`) pages for any new config fields (`configurations/config-file.md`), APIs (`httpapi/http-api.md`), scenarios (`scenarios/*.md`), overview (`readme.mdx`), and `static/llms.txt`.
