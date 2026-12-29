---
title: Editors, MCP and completions
description: Inspect flakes from a coding assistant, validate TOML and complete commands in your shell.
---

# Editors, MCP and completions

Use [MCP](#mcp-server-for-ai-assistants-jdix-mcp) to inspect projects from an assistant, [JSON Schema](#toml-schema-for-editors-jdix-schema) to catch configuration mistakes or [completions](#shell-completions-jdix-completion) to discover flags in your terminal.

## MCP server for AI assistants (`jdix mcp`)

`jdix mcp` starts a **strictly read-only** [Model Context Protocol](https://modelcontextprotocol.io/) server over stdio (JSON-RPC 2.0, protocol `2024-11-05`). It lets AI assistants inspect flakes, evaluate pure expressions, check store metadata, and diagnose environment issues without modifying files, building derivations, or mutating locks.

### Available tools

All five tools declare `readOnlyHint: true`, `destructiveHint: false`, `idempotentHint: true`, and `openWorldHint: false`:

| Tool | Parameters | What it returns |
|---|---|---|
| `doctor` | *(none)* | JSON report of sandbox availability, store root, source cache, binary caches, and `nix` symlink status (`jdix doctor --json`). A problem that it finds is in the report, not an error |
| `info` | `flake?: string` (default `"."`) | Flake description, locked source metadata, and inputs (`jdix info --json`) |
| `ls` | `flake?: string`, `all_systems?: boolean` | Flake outputs as JSON (`jdix ls --json`) |
| `eval` | `target?: string`, `expr?: string`, `apply?: string`, `raw?: boolean` | Evaluated flake attribute or pure Nix expression |
| `store_info` | `refs?: string[]`, `recursive?: boolean` | Store status (when `refs` is omitted) or verified metadata / closure info for store paths or flake references |

The server runs one tool at a time and has no time limit for it. Up to 1000 more calls can wait for their turn. It refuses others with an error. Waiting for another `jdix`, a slow download or a large project can take minutes. Meanwhile it still answers requests that need no tool, such as `ping`. If the client cancels a tool call (`notifications/cancelled`), as many do after their own time limit, the server ends it and goes on with the next one. A tool also ends with the server.

### Client configuration

Register `jdix mcp` as a stdio MCP server in your editor or coding agent (Claude Code, Cursor, VS Code, Antigravity, etc.):

```json
{
  "mcpServers": {
    "jdix": {
      "command": "jdix",
      "args": ["mcp"]
    }
  }
}
```

## TOML schema for editors (`jdix schema`)

`jdix schema` prints the JSON Schema describing `jdix.toml`, `jdix.local.toml`, and `~/.config/jdix/config.toml` (generated directly from the CLI's typed configuration registry):

```sh
mkdir -p ~/.cache/jdix
jdix schema > ~/.cache/jdix/config.schema.json
```

Use it with [Even Better TOML / Taplo](https://taplo.tamasfe.dev/) in VS Code or Neovim by adding a schema directive at the top of `jdix.toml` or `~/.config/jdix/config.toml` (use an absolute path — Taplo resolves relative paths against the TOML file and does not expand `~`):

```toml
#:schema /home/you/.cache/jdix/config.schema.json

extra-substituters = ["https://my-team.cachix.org"]
connect-timeout = 20
```

Or bind it globally in `.taplo.toml` (replacing `/home/you` with your home directory):

```toml
[[rule]]
include = ["**/jdix.toml", "**/jdix.local.toml", "**/jdix/config.toml"]
schema = { path = "/home/you/.cache/jdix/config.schema.json" }
```

## Shell completions (`jdix completion`)

Generate self-contained completion scripts for `bash`, `zsh`, `fish`, `nu` (`nushell`), `elvish`, or `powershell` (`pwsh`):

::: tabs
== Bash
```sh
mkdir -p ~/.local/share/bash-completion/completions
jdix completion bash > ~/.local/share/bash-completion/completions/jdix
```
== zsh
```sh
mkdir -p ~/.zfunc
jdix completion zsh > ~/.zfunc/_jdix
# Ensure ~/.zfunc is in $fpath before compinit in ~/.zshrc:
# fpath=(~/.zfunc $fpath)
# autoload -Uz compinit && compinit
```
== fish
```fish
mkdir -p ~/.config/fish/completions
jdix completion fish > ~/.config/fish/completions/jdix.fish
```
== Nushell
```nu
let dir = ($nu.data-dir | path join "vendor/autoload")
mkdir $dir
jdix completion nushell | save -f ($dir | path join "jdix.nu")
```
== PowerShell
```powershell
jdix completion pwsh | Out-File -Encoding utf8 jdix.ps1
# Source jdix.ps1 from your $PROFILE
```
:::
