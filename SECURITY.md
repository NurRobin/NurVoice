# Security policy

NurVoice reads the keyboard, records audio and can install updates, so security reports are welcome and taken seriously.

## Reporting a vulnerability

Please do not open a public issue. Use one of these:

- GitHub: **Security → Report a vulnerability** on this repository (private advisory)
- Mail: feedback@nurrobin.de with "security" in the subject

Include the version (`nurvoicectl --version`), the system and what an attacker needs to be able to do first. You will get an answer within a week. Fixes go into a new release; the advisory names you unless you prefer not.

## Supported versions

Only the newest release gets fixes while NurVoice is below 1.0.

## How it is built

[docs/security.md](docs/security.md) describes what the programs can reach, where they trust input, how updates and model downloads are verified, and the known weak spots.
