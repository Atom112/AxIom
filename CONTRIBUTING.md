# Contributing to AxIom

- Branches: feature branch `dev-<type>-<topic>` from `dev`; PRs target `dev`; `dev` is never behind `master`; never force-push `dev`/`master`.
- Commits: Conventional Commits (`type(scope): subject`, imperative, <=72 chars). Each round of work gets a local commit scoped to the files it touched.
- Keep diffs minimal: no drive-by refactors, no dependency upgrades unrelated to the change, no formatting churn.
- Follow `AGENTS.md` (especially Section 2), `schema/*.v1.json`, and `crates/axiom-capi/ABI.md` for the frozen v1 contracts. Wire changes are append-only unless `abi_version`/`schema_version` is intentionally bumped.
- Documentation contributors: use the source-of-truth map in `docs/README.md` to find canonical files and keep docs in sync with behavior changes.
- User-visible behavior changes add a `CHANGELOG.md` entry in the same change (Keep a Changelog format); contract changes note their `schema_version`/`abi_version` impact.
- Never commit real API keys, accounts, personal paths, or captured user data. Fixtures use constructed content only.
- Suspected vulnerabilities go through `SECURITY.md`, never public issues.
- Verification must be honest: report the concrete commands, platform, and observed result. Never claim an unexecuted or cross-compiled check as verified.
- Run the narrowest relevant acceptance commands from `AGENTS.md` before opening a PR; update `tests/contracts/` by hand when behavior is intentionally changed, never by auto-overwriting expectations.
- CI must not call real model providers. Name preflight (`node scripts/names.mjs --check`) is read-only and never claims packages.
