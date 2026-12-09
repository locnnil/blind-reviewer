# Knowledge Base

IMPORTANT: Read the `.kb/agents.md` file.

- [.kb/agents.md](.kb/agents.md) - Structure and rules of the knowledge base. You MUST read this file.
- [.kb/orchestrator.md](.kb/orchestrator.md) - The blind-orchestrator crate: laws, module map, step machine, definitions contract, agent stop, verified Workshop facts, testing (unit, E2E in an LXD VM, GitHub Actions).

# Blind loop - Host Orchestrator App

The document [blind-review-loop.md](./blind-review-loop.md) has the architecture where the host orchestrator app will be used.
Your goal is to implement the host orchestrator app in rust.

Regarding writing rust code, write idiomatic, safe, production-grade Rust:
1. Respect existing types, traits, module boundaries, and Cargo.toml dependencies; do not add new crates without asking.
2. Prefer borrowing (&T, &str, &[u8]) over .clone() and explain any clone, Arc/Rc, or Cow usage. Never use `unsafe` unless requested and documented with a // SAFETY: comment.
3. Return Result or Option instead of panicking; avoid .unwrap() and .expect() in non-test code.
4. Use idiomatic iterators, pattern matching, and clear doc comments on public items.
5. Include unit tests for new logic and ensure code is compatible with rustfmt and clippy.
