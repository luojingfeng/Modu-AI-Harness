# Security Policy

## Supported versions

Modu AI Harness is pre-1.0. Security fixes are made on the `main` branch and
included in the next release; we do not maintain separate security branches
for older versions. Please make sure a report still reproduces on the latest
`main` before submitting it.

## Reporting a vulnerability

Please report security issues **privately** — do not open a public issue,
discussion, or pull request.

Use GitHub's private vulnerability reporting:

1. Open the repository's **Security** tab.
2. Click **Report a vulnerability**.
3. Describe the issue, the affected version/commit, and reproduction steps.

If private reporting is unavailable to you, contact the maintainer privately
through their GitHub profile ([@luojingfeng](https://github.com/luojingfeng)).

Please include, when possible:

- a description of the vulnerability and its impact;
- steps or a proof of concept to reproduce it;
- the affected commit, operating system, and configuration;
- any suggested fix or mitigation.

We aim to acknowledge reports within a few days and will keep you updated as
we investigate. Please allow time for a fix and release before public
disclosure.

## Areas of particular interest

Reports about the following are especially valuable:

- bypassing the permission layer or the workspace file boundary
  (out-of-workspace reads, writes, or command execution);
- sandbox or process-tree containment escapes;
- credential leakage (API keys or OAuth tokens to the wrong endpoint, into
  logs, session files, or third-party sites), including SSRF in `WebFetch` or
  MCP transports;
- remote code execution through project-controlled inputs such as
  `.mcp.json`, `.modu/` files, skills, or repository content;
- vulnerabilities in how `modu-server` authenticates or isolates local
  socket clients.

## Out of scope

- Issues that require an already-compromised machine or an attacker who can
  already modify `~/.modu/` (which holds explicit user configuration and
  credentials).
- Prompt-injection style model behaviour that does not cross a permission,
  sandbox, or credential boundary enforced by the harness.
- Denial of service caused purely by the model provider or the chosen model.
