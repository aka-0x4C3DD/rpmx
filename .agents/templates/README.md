# Sanitized AI Agent & Automation Templates

This directory contains **host-agnostic, secret-free** configuration templates for contributors using AI coding assistants or MCP integrations with `rpmx`.

## Repository vs. Host Boundary

- **Tracked in Repository (`.agents/`):**
  - Repository rules (`AGENTS.md`, `GEMINI.md`, `.agents/rules/*.md`)
  - Sanitized templates in `.agents/templates/` using `${ENV_VAR}` placeholders only
- **Never Committed or Bundled (Host-Local Only):**
  - Personal API keys, GitHub/COPR/OBS/Sonar/Aikido tokens, SSH keys, or `.env` files
  - Host user paths (`/home/<user>/...`)
  - Local assistant session transcripts or history (`~/.gemini/`, `~/.claude/`, `~/.codex/`)
  - Local analyzer/tool caches (`graphify-out/`, `.qlty/`, `mutants.out*/`)

## Quick Setup

1. Copy `.agents/templates/env.agent.example` to your local untracked environment file (never commit real secrets):

   ```bash
   cp .agents/templates/env.agent.example .env.agent.local
   ```

2. Populate required tokens in your shell or OS keyring before launching your editor/agent.
3. If your MCP client reads a project-local config, copy `.agents/templates/mcp-servers.example.json` to your local client path and ensure only `${ENV_VAR}` references are used.
