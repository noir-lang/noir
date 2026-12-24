---
title: Language Server
description: Learn how to install, configure, start, and integrate the Noir Language Server (LSP).
keywords: [Nargo, Language Server, LSP, VSCode, Visual Studio Code]
---

Noir includes a built-in Language Server Protocol (LSP) server via `nargo lsp`. This guide covers how to install, configure, start, and integrate it with your editor.

## Install

The language server is bundled with `nargo`. Once you have installed Noir, verify that the `lsp` subcommand is available:

```bash
nargo lsp --help
```

For Visual Studio Code, install the official [vscode-noir](https://github.com/noir-lang/vscode-noir) extension from the [Visual Studio Marketplace](https://marketplace.visualstudio.com/items?itemName=noir-lang.vscode-noir).

## Start

Editor integrations normally launch the server automatically, but you can also start it directly over stdio:

```bash
nargo lsp
```

Run it from (or point your editor workspace root to) the directory containing `Nargo.toml` so the server can resolve your project configuration and dependencies.

## Configure

When using `vscode-noir`, the following settings control the language server:

- **Noir: Enable LSP** — Enables or disables launching `nargo lsp`.
- **Noir: Nargo Flags** — Extra flags passed when invoking `nargo lsp`.
- **Noir: Nargo Path** — Absolute path to the `nargo` binary when it is not on your editor's `PATH`.
- **Noir > Trace: Server** — Set to `"messages"` or `"verbose"` to log LSP traffic for debugging.

## Integrate

Any editor with LSP support (such as Neovim, Helix, Emacs, or Zed) can integrate with Noir by configuring it to run `nargo lsp` for `.nr` files with the workspace root set to the directory containing `Nargo.toml`.