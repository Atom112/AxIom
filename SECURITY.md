# Security policy

## Supported versions

Only the latest tagged release line receives security fixes.

## Reporting a vulnerability

Please report suspected vulnerabilities privately to the maintainers by
opening a GitHub Security Advisory
(https://github.com/axiom-native/AxIom/security/advisories/new) or contacting
the repository owner directly. Do not open public issues for suspected
security problems.

Include: the affected component (crate, binding, or script), a minimal
reproduction, and any advisory IDs you already identified. Expect an
acknowledgement within a week.

## Scope notes

AxIom is an in-process library: it never holds credentials outside the
configured provider clients, never fetches URLs, and sanitizes errors,
logs, and diagnostics (see docs/observability.md). Host applications remain
responsible for the code and data they register as tools, providers, and
stores.
