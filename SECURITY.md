# Security Policy

## Scope

Footprints sits between AI agents and the disk. It stores copies of files, restores them on undo
and answers requests from agents through its MCP server. A flaw here can lose data, leak it or let
an agent write where it should not. Issues in scope include:

- An undo, a forced undo or a session undo that writes, deletes or overwrites a file other than
  the one recorded, for example through a crafted path, a symlink swap or a tampered ledger
- A blob hash or stored path that reaches outside the data directory when read
- A crafted archive that `footprints import` accepts and that then makes Footprints touch anything
  outside the data directory or pair a planted pre-image with a new tool call
- `footprints prune` or the automatic size budget deleting an action or a stored copy that is
  still needed
- A pruned archive that `footprints import` cannot restore
- `footprints install` writing anything other than its own hook entries into an agent's settings
  file or losing the entries already there
- The daemon recording or following paths outside its roots or the data directory
- The menu bar app undoing anything other than the action shown or offering a forced undo
- A hook payload that makes `footprints hook` run a command, block the agent or corrupt the ledger
- The MCP server accepting a request that changes files beyond what `footprints_undo` documents
- Stored file contents readable by other users because of the permissions Footprints creates
- A conflict check that can be bypassed, so an undo silently overwrites a later change
- Any case where Footprints sends data off the machine

## Out of scope

- What an agent does before Footprints records it. The same goes for changes outside the watched
  directory. Both limits are documented in [docs/undo.md](docs/undo.md)
- Secrets that an agent wrote into a file and that are then stored in the blob store as designed.
  Keeping the data directory private is covered in
  [docs/data-and-privacy.md](docs/data-and-privacy.md)
- Network calls being impossible to undo
- Findings that need root access or physical access to the machine

## Supported versions

Only the latest release and the `main` branch get security fixes.

## Reporting a vulnerability

Please do not open a public issue for a security problem. Report it privately instead:

- Email: security@isaacadjei.me
- GitHub: [report a vulnerability](https://github.com/zaccesss/footprints/security/advisories/new)

Please include the version or commit, the operating system, the steps to reproduce and what an
attacker could achieve. Expect a reply within 7 days and a fix within 14 days of confirmation where
one is possible.

## The shared policy

> [!NOTE]
> The full policy, covering scope, the disclosure process and expected response times, is in
> [zaccesss/security-policy](https://github.com/zaccesss/security-policy) and on
> [isaacadjei.me/security-policy](https://isaacadjei.me/security-policy). This file takes
> precedence where the two differ.
