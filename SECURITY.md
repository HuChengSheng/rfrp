# Security policy

[简体中文](https://github.com/HuChengSheng/rfrp/blob/main/SECURITY_zh.md) · [Project overview](https://github.com/HuChengSheng/rfrp/blob/main/README.md)

**[Report a vulnerability privately on GitHub](https://github.com/HuChengSheng/rfrp/security/advisories/new)**. Please keep security details out of public issues, discussions and pull requests.

## Supported versions

| Version | Security support |
|---|---|
| `0.3.x` | Supported. Use the latest patch release in this series. |
| `0.2.x` | Supported. Use the latest patch release in this series. |
| `0.1.x` | No longer maintained. Follow the [upgrade guide](https://github.com/HuChengSheng/rfrp/blob/main/docs/usage.md#upgrade-and-rollback). |
| `main` | Reports are welcome for development builds. Include the commit ID. |

## What to report

Report suspected vulnerabilities affecting `rfrpc`, `rfrps`, the dashboard, the Rust SDKs or the packages and images distributed by this project. Both native and frp compatibility modes are in scope. Examples include unauthorized access to private services, port mappings that bypass account restrictions, exposed credentials and remote crashes.

If you are unsure whether an issue affects security, use the private form. For ordinary bugs and usage questions, use [GitHub Issues](https://github.com/HuChengSheng/rfrp/issues).

## What to include

- The affected component and version, operating system, architecture and installation method. For mixed deployments, include both endpoints and their versions.
- The mode, transport, authentication method and permissions required to reproduce the issue.
- The smallest configuration and steps that demonstrate the problem in an isolated environment you control. Explain what you expected, what happened and who could be affected.
- Relevant log excerpts or screenshots, if useful. Use test data and replace secrets and identifying details with placeholders.

Do not send production configuration files, Connection Keys, tokens, private keys, passwords or session cookies. Remove private addresses and customer data from attachments. If a credential was exposed, revoke or rotate it.

## Coordinated disclosure

Use the private report to discuss reproduction, affected versions, mitigations and a fix with the maintainers. Please coordinate a disclosure date there before publishing technical details. For confirmed vulnerabilities, maintainers can share upgrade instructions and workarounds through [GitHub Security Advisories](https://github.com/HuChengSheng/rfrp/security/advisories). Let us know if you prefer to remain anonymous.
