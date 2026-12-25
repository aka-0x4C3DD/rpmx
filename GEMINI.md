## Agent Skill and Tool Usage

1. Inspect the available skills before implementing complex tasks.
2. Select the most relevant primary skill and supporting skills.
3. Invoke skills when their documented triggers match the task.
4. Discover available MCP tools before implementing functionality
   that could use them.
5. Prefer existing tools over recreating their capabilities.
6. Validate tool schemas, inputs and outputs.
7. Never invent tool names or assume unavailable capabilities.
8. Do not invoke unrelated skills or agents unnecessarily.
9. Follow existing project architecture and design guidelines.
10. Verify implementation with actual builds and tests.

## Always-On Coding Rules

- Apply **`ponytail` (`full`)** on every coding turn: smallest complete change, no premature "for later" code, `shortcut: <limit>, <when to upgrade>` comments on temporary limits, and end coding replies with 1–2 lines noting anything skipped/not checked and any risk. *(Receipt: missed on `feat/phase-1-detect`, 2026-11-29.)*
- Maintain a **Run Journal** in [docs/operations/journal.md](docs/operations/journal.md): after every run, append a concise entry recording **Before** (what existed), **During** (what was changed/verified), and **End** (final state, tests, and branch/commit). *(User rule, 2026-11-29.)*
- **Commit when tests pass & push completed phases:** Whenever all verification tests pass on a non-`main` topic branch, commit cleanly using Conventional Commits without waiting for a request; upon completion of a phase, push the verified topic branch to `origin` (never commit or push directly to `main`; PRs only on request). *(User rule, 2026-12-03.)*

## Task Router

| When you are… | Rule that applies | Open before acting |
|---|---|---|
| Writing, fixing, refactoring, or choosing deps | Read touched code first; write the shortest complete diff; delete bloat | `ponytail` + `rust-pro` |
| Adding or changing behavior | Strict TDD: write failing unit + `MOCK_BACKEND` test first, watch red, then implement | `test-driven-development` |
| Starting a task or saving work in Git | Branch per milestone, Conventional Commits (never commit/push directly to `main`; PRs only on request) | `create-branch` + `commit` |
| Finishing a run or completing a phase | Append **Before / During / End**, commit verified work, and push completed phase branches to `origin` | `docs/operations/journal.md` + `commit` + `git-pushing` |
| Reviewing changes or a PR | Zero-auth local review gate (`ponytail-review`, `differential-review` for security/auth/privilege diffs, `code-reviewer`) + `qlty` + local `graphify`; keep `.gitar/`, `.qlty/qlty.toml`, and `.sonar-config.json` aligned; answer all PR review comments, fix findings, re-run reviews, and never merge until every review & check reports clear | `ponytail-review` |
| Editing CI/CD workflows | Keep all quality gates (`fmt`, `clippy`, `test`, `msrv`, `cargo-deny`) | `ci-cd-and-automation` |
