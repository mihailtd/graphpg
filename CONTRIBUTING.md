# Contributing

Issues and pull requests are welcome.

## Setup

You need a recent stable Rust toolchain (see `rust-toolchain.toml`) and PostgreSQL 18 with the extensions in `docker/init.sql` (pgvector among them). The simplest way:

```bash
docker compose up -d        # PostgreSQL 18 with the integrated extensions (docker/test-pg), database graphpg_test on localhost:5432
cargo test --workspace
```

To use another database, set `TEST_DATABASE_URL`. The tests create their own schemas (`*_fixture`, `app_public`, `interfaces_and_unions`) and leave them in place; use a throwaway database.

## Monorepo commands

The repository is a [moon](https://moonrepo.dev) workspace: Rust in `crates/graphpg`, the embedded web UIs (`crates/graphpg-ui`, built from the JS packages in `packages/`, GraphiQL in `packages/graphiql-ui` and the board of `graphpg-worker` in `packages/worker-ui`), the end-to-end suite in `e2e/` (TypeScript, with [Drizzle](https://orm.drizzle.team) owning the test schema and migrations), and the documentation website in `packages/website`. moon installs the pinned Rust and Node/pnpm toolchains (`.moon/toolchains.yml`) itself. Install moon, then from the repository root:

```bash
pnpm install               # once: Node dependencies (git hooks are installed on the first moon run)
pnpm db:up                 # PostgreSQL 18 + pgvector (db:down stops it, db:reset wipes it)
pnpm dev                   # build the UI, run graphpg against DATABASE_URL (copy .env.example to .env), GraphiQL on
moon run graphiql-ui:dev   # in a second terminal: rebuild the UI on change (a debug graphpg reads it from disk, reload the page)
pnpm build                 # build the UI, then cargo build
pnpm bundle:graphiql       # build the GraphiQL UI only
pnpm test                  # Rust integration tests, then the end-to-end suite
pnpm test:e2e              # Drizzle migrates + seeds, the built graphpg is queried
pnpm test:e2e:watch        # the same, re-run on change
pnpm db:generate           # after editing e2e/src/schema.ts: writes the next SQL migration
pnpm verify                # typecheck, lint and format check (Rust and TypeScript), as CI runs first
pnpm fix                   # apply rustfmt and Biome fixes
pnpm check                 # verify + all tests
moon run website:dev       # the documentation website at localhost:5173, from docs/, README.md and CHANGELOG.md
```

Two git hooks are installed by moon (defined in `.moon/workspace.yml`, no setup needed):

- **pre-commit** runs typecheck, lint and format on the projects with staged changes, and checks only the staged TypeScript files, so the checks CI runs first fail on your machine first.
- **pre-push** runs the tests affected by the commits you are pushing (against `origin/main`), including the projects that depend on them. It needs PostgreSQL: `pnpm db:up`.

Skip either in an emergency with `git commit --no-verify` / `git push --no-verify`.

## Tests

- The integration tests in `crates/graphpg/tests/` run against a real database, as two programs: `it`, whose tests all run in parallel, and `alone`, for what looks at the whole database (extension detection, the schema watcher), one test at a time (`common::alone()`). A new file is a module of one of them: add it to `it/main.rs` (or `alone/main.rs`), not to `tests/` itself, where cargo would link the whole engine into another program.
- A file creates the schema it needs, guarded by an advisory lock, and writes to that schema only (`common::ensure_forum_fixture_in` is the forum fixture under another name); when you change a fixture, bump its version string so it is rebuilt.
- Shared fixtures live in `crates/graphpg/tests/fixtures/` and `tests/common/mod.rs`.
- One file's tests: `cargo test --test it rls_auth::`.
- The end-to-end suite (`e2e/`) also **explores** the schema it serves (`e2e/src/explore.ts`): every root field, relation, ordering and page, aggregate, grouping and filter the schema advertises is requested, and every filter operator, cursor and id is sent malformed and boundary values. The engine may refuse a request (a typed error), never fail on one (a 5xx or an untyped database error). Run it against any graphpg, a large schema of your own included: `pnpm --filter @graphpg/e2e explore http://localhost:4000/graphql [--only <regex>] [--max <n>]` (it needs `graphql.introspection`).
- The generated-schema snapshot (`tests/it/snapshots/`) is reviewed with `cargo insta review`, or accepted with `INSTA_UPDATE=always cargo test --test it forum_schema::`.
- Tests run in parallel: don't assert on counts of rows that other tests create.

## Pull requests

- Keep changes focused, add or update tests, and run `cargo test --workspace` before pushing.
- Describe behaviour in `docs/` when you add or change a feature. The website copies `docs/`, `README.md` and `CHANGELOG.md` as they are: a new page in `docs/` also needs a sidebar entry in `packages/website/src/.vitepress/config.mts`.
- By contributing you agree that your work is licensed under the project's licenses (MIT OR Apache-2.0).

## Releasing

How CI, publishing and dependency updates fit together is described in [docs/pipelines.md](docs/pipelines.md).

Releases are cut by tagging; the **Publish** workflow does the rest.

1. Bump `version` in `Cargo.toml` (and `Cargo.lock`: run `cargo build`), and run `changelog.d/collect.sh <version>` to move the changelog fragments into a section of `CHANGELOG.md`. Merge to `main` through a pull request.
2. Tag that commit and push the tag:
   ```bash
   git tag -a v1.0.2 -m "graphpg 1.0.2" && git push origin v1.0.2
   ```
   Use a pre-release suffix (`v1.1.0-rc.1`) for release candidates: they get a pre-release on GitHub and no `latest`, `X.Y` or `X` tags.
3. The workflow refuses a tag that is not on `main` or whose version differs from `Cargo.toml`. It then publishes the images `main`'s run already tested and built for that commit (after checking their signature and scanning them again), so pushing the tag right after the merge is fine: it waits for `main`'s run. If `main`'s run failed or its images don't check out, it runs the tests and builds the image itself. Finally it tags and signs the image and creates the GitHub Release with generated notes.

To publish a release's image again (a broken build, a fix to the Publish workflow), run **Publish** by hand from `main` with the tag (`gh workflow run publish.yml --ref main -f tag=v1.0.2`). It checks the tag as above, then builds, scans and signs that tag's commit with `main`'s workflow (without testing it again: it was tested when it was tagged), moves the release's image tag `X.Y.Z` to the new image (and `X.Y`, `X` and `latest` when it is the newest release), and updates the digest in the existing GitHub Release. `edge` does not move.

Every push to `main` also publishes `ghcr.io/mihailtd/graphpg:sha-<short hash>` and `:edge`.

Release notes are generated from merged pull requests and grouped by label (`breaking`, `feature`, `bug`, `security`, `documentation`, `dependencies`; `skip-changelog` hides one). Label pull requests before tagging.
