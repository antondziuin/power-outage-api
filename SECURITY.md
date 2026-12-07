# Security Policy

## Reporting a Vulnerability

If you discover a security vulnerability in `power-outage-api`, please report it responsibly via GitHub Security Advisories (private vulnerability reporting) rather than opening a public issue.

Please include:
- A clear description of the issue and affected component (`dtek-data-api`, `dtek-remote-worker`, `web/`, or a specific crate).
- Steps to reproduce or a minimal proof of concept.
- Potential impact and any suggested mitigation.

## Deployment Security Checklist

1. **Bind locally behind TLS reverse proxy**: keep `POWER_API_HOST=127.0.0.1` and terminate HTTPS in Nginx / Caddy / reverse proxy.
2. **Protect admin & worker credentials**:
   - Store `POWER_ADMIN_PASSWORD_FILE` with `0600` permissions.
   - Use high-entropy secrets for `POWER_WORKER_TOKEN`, `POWER_PROXYHUB_API_KEY`, and `TELEGRAM_BOT_TOKEN`.
   - Never commit `.env` files, SQLite databases (`*.db`), or backup archives.
3. **Isolate MCP host**: bind `POWER_MCP_HOST` to a dedicated TLS virtual host and issue separate per-client revocable MCP bearer tokens via `/admin/mcp`.
4. **Restrict outbound access in test environments**: set `POWER_OUTBOUND=loopback` when running staging or integration tests to block accidental external provider requests.
