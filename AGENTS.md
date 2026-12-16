# Working on Senate

- Start with the behavior that must hold. Check [the architecture](docs/architecture.md) and trace the affected path through its callers before editing.
- Keep Senate usable on its own. Put deployment-specific defaults and provider integrations in downstream applications. Reuse public APIs and expose only the capability a consumer needs.
- Preserve local-first operation and zero telemetry. Make external service selection and data sharing explicit. Document new network behavior in [Privacy & Network Endpoints](docs/privacy.md).
- Preserve the distinction between a person, a role and the session acting for them. Check authority at the point of action, including after a retry or wake.
- Keep the committee log append-only. For changes to persisted events or wire types, test old data and replay as well as fresh writes.
- Use isolated homes and loopback fixtures for agents and daemons. Never point tests at a live session, a personal profile or production credentials.
- Follow [the contributor checks](CONTRIBUTING.md#verification). Compare against a baseline and vary one factor at a time. For races, capture the failing order and test it without adding sleeps or retries.
- Report what you ran, what changed and what remains unverified. Keep release and deployment separate from development.
