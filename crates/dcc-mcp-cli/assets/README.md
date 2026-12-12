# Windows client icon

The Client role uses Return / Sweep from
`backup/2026-12-12/marks/client.svg` ([original][mark]). The matching
`backup/2026-12-12/exports/client/app.ico` retains the digest below.

[mark]: https://github.com/dcc-mcp/artwork/blob/86cf44ff5d8b1232fc8c1ac8e6544beb2994dac4/marks/client.svg

`client.ico` is a byte-for-byte copy of the [Return (D) client icon](https://github.com/dcc-mcp/artwork/blob/86cf44ff5d8b1232fc8c1ac8e6544beb2994dac4/exports/client/app.ico) from `dcc-mcp/artwork`.
The [upstream manifest](https://github.com/dcc-mcp/artwork/blob/86cf44ff5d8b1232fc8c1ac8e6544beb2994dac4/exports/manifest.json) records its SHA-256:

```text
7a8cd06959e871bedbb3d27dfd343069098279699962965de08ac7641c6d5fa4
```

Both `dccmcp.exe` and `dcc-mcp-cli.exe` embed this same icon. Each binary has its own Windows file description and original filename. The build reads only the vendored ICO; it does not fetch or render artwork. When updating the icon, update the immutable source links and digest together.
