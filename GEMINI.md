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

## Always-On Coding Rule

- Apply **`ponytail` (`full`)** on every coding turn: smallest complete change, no premature "for later" code, `shortcut: <limit>, <when to upgrade>` comments on temporary limits, and end coding replies with 1–2 lines noting anything skipped/not checked and any risk. *(Receipt: missed on `feat/phase-1-detect`, 2026-11-29.)*

## Task Router

| When you are… | Rule that applies | Open before acting |
|---|---|---|
| Writing, fixing, refactoring, or choosing deps | Read touched code first; write the shortest complete diff; delete bloat | `ponytail` + `rust-pro` |
| Adding or changing behavior | Strict TDD: write failing unit + `MOCK_BACKEND` test first, watch red, then implement | `test-driven-development` |
| Starting a task or saving work in Git | Branch per milestone, Conventional Commits (never commit directly to `main`; push/PR only on request) | `create-branch` + `commit` |
| Reviewing changes or a PR | Full plain-English quality & lean review with concrete failure cases | `ponytail-review` |
| Editing CI/CD workflows | Keep all quality gates (`fmt`, `clippy`, `test`, `msrv`, `cargo-deny`) | `ci-cd-and-automation` |
