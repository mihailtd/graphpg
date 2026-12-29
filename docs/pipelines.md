# Pipelines

How code gets checked, built and released. The workflows live in [`.github/workflows/`](../.github/workflows); the task definitions they call live in the [moon](https://moonrepo.dev) projects ([`crates/graphpg/moon.yml`](../crates/graphpg/moon.yml), [`e2e/moon.yml`](../e2e/moon.yml)), so anything CI runs can be run locally with the same command.

| Trigger | Workflow | What happens | Publishes? |
|---|---|---|---|
| Pull request (any branch) | CI | static checks, tests, example, container build | no |
| Push to `main` | Publish (runs CI first) | everything above, then build, scan, tag, sign | images `graphpg` + `graphpg-worker`: `:edge`, `:sha-…` |
| Tag `vX.Y.Z` | Publish | tag verification, then `main`'s images for the commit promoted (or, without them, as for `main`), plus a GitHub Release | images `:X.Y.Z`, `:X.Y`, `:X`, `:latest` |
| Push to `main` touching the docs | Pages | build the documentation website, deploy it | the site on GitHub Pages |
| Weekly | Dependabot | opens PRs for Cargo, npm, GitHub Actions and Docker updates | no |

Branches never publish an image: a pull request only builds and tests.

Jobs run on the runners named by the repository variable `CI_RUNS_ON` (GitHub-hosted when it is unset). Pull requests from forks always run on GitHub-hosted runners, whatever it says, so code from outside the repository never runs on self-hosted machines.

## CI (`ci.yml`)

Runs on pull requests and manually, and is called by Publish before anything is released.

```mermaid
flowchart LR
  check["check<br/>typecheck · lint · format<br/>(Rust + TypeScript)"]
  check --> test["test<br/>cargo test against PostgreSQL 18 + pgvector"]
  check --> e2e["e2e<br/>Drizzle migrates + seeds, built graphpg is queried"]
  check --> example["example<br/>serve examples/blog and run a query"]
  check --> image["image (PRs only)<br/>build the release image, start it, query it"]
```

- **check** runs first and everything else waits for it, so a formatting or type error fails in about a minute rather than after the long jobs. It runs `moon run :typecheck :lint :format`: `cargo check`, `clippy -D warnings` and `cargo fmt --check` for Rust, `tsc` and Biome for TypeScript. Locally: `pnpm verify`, and `pnpm fix` to apply the fixes.
- **test** runs the Rust integration tests against a real PostgreSQL service container.
- **e2e** runs `moon run e2e:typecheck e2e:test`. moon installs the pinned toolchains (`.moon/toolchains.yml`), builds the `graphpg` binary, then the vitest suite uses Drizzle to migrate and seed the database, starts the binary and sends GraphQL requests to it.
- **example** starts graphpg against `examples/blog` and checks the documented query returns data.
- **image** (pull requests only) builds the production Dockerfiles (`Dockerfile` and `docker/worker.Dockerfile`) without pushing, runs the containers against PostgreSQL and checks they serve and shut down cleanly. It catches a broken Dockerfile before it reaches `main`.

## Publish (`publish.yml`)

Runs on pushes to `main` and on `v*` tags, and by hand to republish a tag. A run in progress is never cancelled: a newer push to `main` waits for it.

```mermaid
flowchart LR
  vt["verify-tag<br/>(tags only)"] --> promote
  plan["plan<br/>pick platforms"] --> promote
  promote["promote<br/>(tags only)<br/>main's checked images"] -->|promoted| merge
  promote -->|"not promoted,<br/>or main"| ci
  ci["CI<br/>(the whole workflow above)"] --> build
  build["build + scan<br/>one native job per platform<br/>push by digest, Trivy scan"] --> merge
  merge["merge + sign<br/>multi-arch tags, cosign signature"] --> release["release<br/>(tags only)<br/>GitHub Release"]
```

1. **verify-tag** (tags only) refuses a tag that is not on `main` or whose version differs from `Cargo.toml`.
2. **plan** chooses the platforms: `linux/amd64`, and `linux/arm64` when the repository variable `ARM_RUNS_ON` names a runner for it (`gh variable set ARM_RUNS_ON --body '"ubuntu-24.04-arm"'`; GitHub's are free for public repositories). It is not set: releases up to 1.7.0 have an arm64 image, later ones do not. `main` builds the same platforms as a release, so a tag can promote its images.
3. **promote** (tags only) skips the test and build when `main`'s Publish run already did them for the tagged commit. It waits for that run (up to 40 minutes) and takes its per-platform images only if the run succeeded, the images are signed by this workflow on `main`, labelled with the commit, exactly the planned platforms, and still pass a Trivy scan. Otherwise the tag is tested and built itself, as below; nothing fails.
4. **CI** must pass (on `main`, and on a tag that was not promoted). Nothing below runs if it fails.
5. **build** builds one image per platform on a native runner and pushes it by digest, without a tag. The image is scanned with Trivy for fixable HIGH and CRITICAL vulnerabilities before any tag exists; a finding fails the run and nothing is tagged.
6. **merge** combines the per-platform images (built, or promoted) into one multi-arch image, applies the tags and signs it with keyless [cosign](https://docs.sigstore.dev/) (the workflow's OIDC identity).
7. **release** (tags only) creates the GitHub Release with the image digest, the `cosign verify` command and notes generated from merged pull requests, grouped by label ([`release.yml`](../.github/release.yml)).

Tags: `main` gets `:edge` and `:sha-<short hash>`. A release tag `vX.Y.Z` gets `:X.Y.Z`, `:X.Y`, `:X` and `:latest`; a pre-release suffix (`v1.1.0-rc.1`) gets a GitHub pre-release and only its exact version tag.

### Container build caching

The Dockerfile compiles dependencies in their own layer, against stand-in sources, before copying the real source. That layer gets the manifests without the project's version, so it changes only when a dependency does: a source change or a release recompiles just this project's crates.

Self-hosted runners keep the layers on their own disk: the builder has a fixed name and `keep-state`, and drops what it used longest ago above 15 GB. GitHub-hosted runners start empty and use the GitHub Actions layer cache instead (`cache-from`/`cache-to type=gha`).

## Website (`pages.yml` and Cloudflare Workers)

Builds and verifies the documentation website in `packages/website`, which is deployed to Cloudflare Workers (`wrangler.jsonc`, static assets from `packages/website/src/.vitepress/dist`) at `https://graphpg.com/`. The site is [VitePress](https://vitepress.dev): a features page of its own, and the guides, introduction and changelog copied from `docs/`, `README.md` and `CHANGELOG.md` at build time (`packages/website/sync.mjs`), so they have one source. Links between those pages stay on the site; links to the rest of the repository go to GitHub.

- `pages.yml` runs on every pull request and on pushes to `main` that change the docs, README, changelog, version in `Cargo.toml`, `wrangler.jsonc` or the site, catching dead links or pages VitePress cannot compile.
- Production deploys via Cloudflare Workers Builds (`pnpm install --frozen-lockfile && pnpm --filter @graphpg/website run build`, `npx wrangler deploy`).
- The site is served at the root of `https://graphpg.com/` (`SITE_BASE` defaults to `/` and `SITE_URL` to `https://graphpg.com/`; repository variables `PAGES_BASE` and `SITE_URL` override them if needed).
- Locally: `moon run website:dev` serves it with reload; `moon run website:build` builds it into `packages/website/src/.vitepress/dist`.

## Dependabot (`dependabot.yml`)

Weekly update PRs for Cargo (minor and patch grouped), npm (minor and patch grouped), GitHub Actions (grouped) and the Docker base images. Security updates are enabled for the repository. Dependabot PRs run the same CI as any other pull request. Actions are pinned by commit SHA and base images by digest, and Dependabot keeps the pins current.

`pnpm-workspace.yaml` overrides `esbuild` to a patched version because `drizzle-kit` pins older ones with known advisories; remove the override once drizzle-kit ships a patched esbuild.

## Releasing

See [CONTRIBUTING.md](../CONTRIBUTING.md#releasing): bump the version in `Cargo.toml`, merge to `main`, tag that commit.
