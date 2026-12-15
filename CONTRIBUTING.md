# Contributing to axp-cu

Thanks for your interest in `axp-cu`. Contributions — bug reports, platform backend fixes,
tests, documentation improvements, and pull requests — are welcome.

## Ways to contribute

- **Discuss the design.** Open an issue to ask a question, point out a gap, or challenge a
  decision. Honest technical pushback is valued.
- **Propose a change via RFC.** Anything that affects the public surface (capabilities,
  coherence protocol, security model, transports) goes through a written proposal in an issue
  or PR so the rationale is recorded and reviewable.
- **Improve platform backends.** Test and harden `axp-cu-linux`, `axp-cu-macos`,
  `axp-cu-windows`, or `axp-cu-osworld` on real desktop environments.
- **Improve docs.** Clarifications, examples, and corrections are appreciated.

## PR / RFC flow

1. **Open an issue first** to sketch the idea and gauge interest, so effort isn't wasted on
   something out of scope.
2. **Submit a PR** with a clear description of the motivation, design, security implications,
   and backward compatibility.
3. **Discussion happens on the PR.** Decisions favor clear technical reasoning and the project's
   design principles.

Small, non-protocol changes (typos, doc fixes, bug fixes) can go straight to a PR.

## Design principles

`axp-cu` aims to be **safe by default, honest about platform guarantees, and interoperable**.
Proposals are weighed against:

- **Security first** — preserve zero `unsafe` code, strict input/key validation, shell/script
  injection hardening, and control/data-plane separation. Changes that weaken the default
  security posture need strong justification.
- **Honest cross-platform guarantees** — backends must state what they provide on Linux, macOS,
  Windows, and OSWorld. They must not imply more or silently fall back to unverified behavior.
- **Interoperability** — stay compatible with AXP (`axp-core`, `axp-transport`, `axp-proto`)
  and standard desktop accessibility / automation tooling.
- **Simplicity** — prefer the smallest design that solves the real need.

## Development setup

`axp-cu` is written in **Rust** (`edition = "2024"`). Use **Rust 1.85 or later**. Run these
commands from the repo root:

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo doc --workspace --no-deps
```

## Code of conduct

Please be respectful and constructive. We follow the [Contributor Covenant](CODE_OF_CONDUCT.md).
Assume good faith, critique ideas rather than people, and keep discussion technical.

## Licensing

By contributing, you agree that your contributions are licensed under the project's **Apache
License 2.0**.

## Community & questions

Join the Discord at <https://discord.gg/jBhFk9kHPg> or open an issue on GitHub.
