# Setup Guides

Choose your MCP client for step-by-step setup instructions.

## Clients

- **[Claude Desktop](./CLAUDE-DESKTOP.md)** — Desktop app, web interface
- **[VS Code + GitHub Copilot](./VSCODE.md)** — Code editor integration
- **[Cursor](./CURSOR.md)** — AI-first code editor

## Quick Navigation

| Client | Status | Guide | Time |
|--------|--------|-------|------|
| Claude Desktop | ✓ Full support | [Setup](./CLAUDE-DESKTOP.md) | 5 min |
| VS Code + Copilot | ✓ Full support | [Setup](./VSCODE.md) | 3 min |
| Cursor | ✓ Full support | [Setup](./CURSOR.md) | 3 min |

## Common Issues

All clients have similar setup — usually just:

1. Install OpenControl via `Install.ps1`
2. Edit config file (2-3 lines added)
3. Restart client
4. Test with "Take a screenshot"

**Issues?** See [TROUBLESHOOTING.md](../../TROUBLESHOOTING.md) for fixes.

## Custom MCP Hosts

Using a custom MCP host? Point it to:

```
C:\Program Files\OpenControl\OpenControl.exe
```

MCP protocol version: **2026-07-28**, and earlier versions through `initialize`

---

**[← Back to QUICKSTART](../../QUICKSTART.md)**
