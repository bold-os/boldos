# Contributing

A clear bug report helps most: the version (`boldos status`), the Mac and its macOS, what you ran, what you saw, what you
expected. Security faults go another way: [SECURITY.md](SECURITY.md).

**Outside code is not accepted yet.** BoldOS is an alpha with one maintainer. When it is accepted, you sign [CLA.md](CLA.md) once.

When it is accepted, these are the rules:

- BoldOS is a host layer for one Mac: it stays up, updates safely, and lets agents work under a person's approval. It will
  not get passwordless `sudo` for agents, analytics, unsigned updates, or a copy of a tool that updates itself.
- One change in a pull request, at most three open for each person. Ask in an issue before a large one.
- "The tests pass" is no evidence for a change to a module, a package script or the updater. Say on which Mac or VM you ran
  it, and what you saw. Name the model, if one wrote it.
- **Never try a module or a package script on the computer you work on.** They run as root and change it. Use the tests
  or a VM.
- Run `sh scripts/ci.sh` with rustup, Xcode and Node 24 ([docs/rust-quality.md](docs/rust-quality.md)).
