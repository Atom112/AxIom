# Contributing to AxIom

- Branches: feature branch `dev-<type>-<topic>` from `dev`; PRs target `dev`; `dev` is never behind `master`; never force-push `dev`/`master`.
- Commits: Conventional Commits (`type(scope): subject`, imperative, <=72 chars). Each round of work gets a local commit scoped to the files it touched.
- Keep diffs minimal: no drive-by refactors, no dependency upgrades unrelated to the change, no formatting churn.
- Follow `AGENTS.md` and the frozen v1 contracts in `docs/adr/0001-v1.md`. Wire changes are append-only unless `abi_version`/`schema_version` is intentionally bumped.
- Never commit real API keys, accounts, personal paths, or captured user data. Fixtures use constructed content only.
- Verification must be honest: report the concrete commands, platform, and observed result. Never claim an unexecuted or cross-compiled check as verified.
- Run the narrowest relevant acceptance commands from `AGENTS.md` before opening a PR; update `tests/contracts/` by hand when behavior is intentionally changed, never by auto-overwriting expectations.
- CI must not call real model providers. Name preflight (`node scripts/names.mjs --check`) is read-only and never claims packages.
