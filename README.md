# postmini

A lightweight, Postman-compatible API client written in Rust. A single ~13 MB `.exe`, with no installer and no runtime.
It reads and writes Postman collection / environment files (v2.1) directly, and runs scripts (`pm.*` API, chai, lodash, CryptoJS, moment, ajv, tv4) in an embedded QuickJS engine.

```
bin\postmini.exe          GUI application (from the command line it can also act as the runner with `run ...`)
bin\postmini-cli.exe      command-line runner only (newman-compatible), for CI - no GUI, so much smaller
```

## How it was built

The Postman installer (dl.pstmn.io) was blocked by the development environment's network rules, so the behaviour was
analysed from Postman's **own open-source runtime** — the same code runs in the desktop app and in newman:
`postman-runtime 7.57`, `postman-sandbox 6.9`, `postman-collection 5.3`, `newman 6.2`, `chai-postman`.
This is where things like the variable resolution order come from (local → data → environment → collection → globals,
max. 19 levels of nested resolution), the script execution order (collection → folder → request), auth inheritance, the
`protocolProfileBehavior` settings, the body-pruning rule, the list of dynamic `{{$...}}` variables and the `pm` API surface.

The behaviour was compared against real newman on the same test collection (`examples/`): the results match; the only
differences are where newman 6's sandbox does not yet support something (top-level `await`) that Postman app 11 and
postmini do.

## Resource usage

Measured on Linux (same code as the Windows build), against a local test server:

| Scenario | Postman / newman | postmini | Ratio |
|---|---|---|---|
| CLI: 41 requests, 85 assertions, chai/ajv/lodash/CryptoJS/moment | newman: 158 MB RAM, 1.35 s CPU | 15 MB RAM, 0.16 s CPU | **10.5× RAM, 8.4× CPU** |
| CLI: 40 requests, `pm.test` on each | newman: 150 MB, 1.08 s CPU | 10.6 MB, 0.03 s CPU | **14× RAM, 36× CPU** |
| CLI: 40 requests without scripts | newman: 157 MB, 0.79 s CPU | 7.9 MB, <0.01 s CPU | **20× RAM, >80× CPU** |
| GUI idle | Postman desktop: ~280 MB at startup, 450–600 MB with a few collections (public measurements) | own heap ~27 MB, **0% CPU** (repaints only on events) | |
| GUI, 5.25 MB JSON response (630,000 lines) displayed | | +24 MB, average UI frame time 0.26 ms | |

Note on the GUI: the measurement environment had no GPU, so software OpenGL (Mesa llvmpipe) added another ~67 MB and
the CPU used while scrolling. On a real Windows machine the GPU driver takes less than that; it is worth checking the
figure in Windows Task Manager on your own machine (side by side with Postman).

Why it is so small: no Electron/Chromium; egui in reactive mode repaints only on events; the JS engine is only created
when there is a script, and the embedded libraries (chai etc.) are loaded on first use; for large responses only the
visible lines are laid out; JSON pretty-printing is streamed, without building a tree.

## Features

**Requests**
- Any HTTP method (custom ones too), `{{variable}}` highlighting in the URL (green = defined, red = undefined), resolved value and its source on hover
- Two-way sync between query parameters and URL, path variables (`/users/:id`), descriptions, Bulk Edit
- Body: none, form-data (text + file, multiple files, content-type), x-www-form-urlencoded, raw (Text/JSON/XML/HTML/JavaScript + Beautify), binary, GraphQL (query + variables)
- Paste cURL directly into the URL field → automatic import (both bash and Windows cmd "Copy as cURL" formats)
- Per-request settings (protocolProfileBehavior): SSL verification, follow redirects, keep original method, keep Authorization on redirect, remove Referer, body for GET, disable URL encoding, disable cookie jar, max. redirects
- Automatic headers (User-Agent, Accept, Accept-Encoding, Cache-Control, Postman-Token, Host, Content-Length) can be shown
- Documentation (description) for requests, folders and collections

**Authorization** (inherited collection → folder → request): No Auth, Inherit, Basic, Bearer, API Key (header/query), JWT Bearer (HS256/384/512), Digest (automatic challenge-response, MD5/SHA-256/-sess, qop), OAuth 1.0 (HMAC-SHA1/256/512, PLAINTEXT, header/body/URL), OAuth 2.0 (token entered manually or "Get New Access Token": Authorization Code, PKCE, Implicit, Password, Client Credentials, Refresh; browser sign-in with a local callback), Hawk, AWS Signature v4 (header and presigned URL), Akamai EdgeGrid

**Response**
- Pretty (formatted JSON/XML/HTML with syntax highlighting), Raw, Preview (images rendered, HTML as text), line filter, word wrap, copy
- Status, time (broken down into DNS / TCP / TLS / TTFB / download), size (headers/body, compressed/uncompressed), remote/local address, TLS version and cipher
- Cookies, Headers, Test Results (All/Passed/Skipped/Failed), Timeline (sent headers, redirect chain), Visualize (template + data)
- Save as example, to file, to clipboard

**Scripts** (Pre-request and Tests, at collection/folder/request level, in Postman order)
- `pm.environment / globals / collectionVariables / variables / iterationData` (get/set/unset/has/clear/toObject/replaceIn)
- `pm.request` is modifiable (headers add/upsert/remove, url.query, body, auth), `pm.response` (code, status, headers, json(), text(), responseTime, responseSize, cookies)
- `pm.test` (sync, async/Promise, `done` callback), `pm.test.skip`, `pm.expect` (real chai 4), `pm.response.to.have.status/header/body/jsonBody/jsonSchema`, `.to.be.ok/success/clientError/serverError/notFound/json/withBody` …
- `pm.sendRequest` (callback and `await`), `pm.cookies` + `pm.cookies.jar()`, `pm.info`, `pm.execution.setNextRequest/skipRequest/location`, `pm.visualizer.set`
- Top-level `await`, `setTimeout/setInterval`, `console.log/info/warn/error`
- `require('lodash' | 'chai' | 'crypto-js' | 'moment' | 'ajv' | 'tv4' | 'uuid' | 'xml2js' | 'csv-parse/lib/sync' | 'atob' | 'btoa')`, global `_`, `CryptoJS`, `tv4`, `moment`, `xml2Json`, `Buffer`
- Legacy API: `tests[...]`, `postman.setEnvironmentVariable…`, `responseBody`, `responseCode`, `responseHeaders`, `responseTime`, `environment`, `globals`, `data`
- Snippet list beside the editor (as in Postman), script timeout and memory limit

**Variables**: environments (default/secret type, bulk edit, export/import), globals, collection variables, data file (CSV/JSON) variables, local variables, 100+ dynamic variables (`{{$guid}}`, `{{$timestamp}}`, `{{$isoTimestamp}}`, `{{$randomInt}}`, `{{$randomEmail}}`, `{{$randomFullName}}` …), environment quick look (👁) with editable values

**Collections**: tree view, drag & drop reordering (into a folder / before an item), right-click menu (add, rename, duplicate, delete, move, export, run, mock), filtering, folder and collection settings (auth, scripts, variables, description, behaviour), saved examples

**Collection Runner**: choose and order requests, iterations, delay, data file (CSV/JSON), `setNextRequest` flow control, stop on first failure, persist variables, live results, filtering, export

**CLI (newman-compatible)**: `postmini-cli run collection.json -e env.json -g globals.json -n 3 -d data.csv --folder X --env-var k=v --global-var k=v --delay-request 100 --timeout-request 5000 -k --bail --reporter-json-export out.json --reporter-junit-export junit.xml --export-environment env-out.json --export-globals … --export-collection … --ssl-client-cert … --ssl-client-key … --ssl-extra-ca-certs … --working-dir … --insecure-file-read --proxy …` (exit code 1 on failure)

**Other**
- Import: Postman collection v1 / v2.0 / v2.1, environment, globals, OpenAPI 3 / Swagger 2 (JSON and YAML; folders by tag, example bodies from schemas, auth, example responses), cURL, from file, from text, from URL, drag & drop
- Export: collection v2.1, environment, globals, runner results
- Code generation for 19 targets: cURL, cURL (Windows cmd), PowerShell, HTTPie, wget, raw HTTP, JS fetch, Node axios, Python requests, Python http.client, Go, Java OkHttp, C# HttpClient, PHP cURL, Ruby, Rust reqwest, Swift, Kotlin, Dart
- History (by date, filtering, save to collection), multiple tabs (unsaved indicator, middle-click to close, tabs restored on restart)
- Console: network log (request/response headers, body), script logs, errors
- Cookie manager (per domain, add, delete), persistent cookie jar
- WebSocket client (headers, sending text messages, ping, message list with filtering, wss too; received binary messages are shown as text, or as a hex preview if not UTF-8)
- Local mock server from saved examples (`x-mock-response-name`, `x-mock-response-code`, path variables, delay, CORS, log)
- Settings: timeout, SSL verification, redirects, max. response size, User-Agent, proxy (none / system: env + Windows Internet Settings / custom HTTP or SOCKS5, auth, bypass list), CA certificates, client certificates (PEM, per host), theme (dark/light), zoom, font size, working directory for relative file paths
- Keyboard shortcuts: Ctrl+Enter send, Ctrl+S save, Ctrl+Shift+S save as, Ctrl+T/N new tab, Ctrl+W close, Ctrl+Tab switch, Ctrl+O import, Ctrl+, settings, Ctrl+B sidebar, Ctrl+Alt+C console, Ctrl +/−/0 zoom

## What's not included (and why)

- Cloud features: account, team workspaces, sync, API Builder, Monitors, Flows, Postbot (AI), public documentation — these are tied to Postman's servers. postmini stores everything locally in plain JSON files (which can be versioned with git).
- HTTP/2, gRPC, MQTT, Socket.IO, GraphQL schema introspection/autocomplete
- NTLM and ASAP auth, JWT RS*/ES* algorithms (the fields are kept for compatibility)
- HTML rendering of `pm.visualizer` (the template and data are shown), HTML preview with a browser engine (shown as text)
- `pm.require` package library, Postman Vault, `pm.execution.runRequest`
- Separate initial / current values for variables (there is one value, as in the v2.1 file format)
- Interceptor / proxy-based traffic capture

## Data location

`%APPDATA%\postmini` (collections: `collections\<id>.postman_collection.json`, environments, globals, history, cookies, settings).
Portable mode: create a `postmini-data` folder next to `postmini.exe` — data is then saved there. Another location: the `POSTMINI_HOME` environment variable.

Only one window can use a data directory at a time: two would overwrite each other's changes.

**Secrets.** On Windows, cookies, history, open tabs, variables of type `secret` and the proxy address are encrypted with your Windows account (DPAPI), so a copy or a backup of the folder is useless for others. This can be switched off in Settings → Data, and it is not used in portable mode, because such data moves between computers. On other systems the files are readable only for you. Collections stay plain Postman files: use `secret` variables instead of entering tokens directly in an Authorization tab.

## Access to local files

A collection from somebody else could try to send your files to its server. Requests and scripts (`pm.sendRequest`) can therefore send only files below the working directory (Settings) and files you have selected or allowed; the app asks before it reads another one. In `postmini-cli` the working directory is the current directory or `--working-dir`; `--insecure-file-read` allows every file.

## Building

On Windows, natively (Rust + Visual Studio Build Tools for the QuickJS and ring C code):
```
cargo build --release
copy target\release\postmini.exe bin\

cargo cli
copy target-cli\release\postmini.exe bin\postmini-cli.exe
```

The two executables come from the same crate, selected by Cargo features:

| Executable | Command | Features |
|---|---|---|
| `postmini.exe` (GUI + `run`) | `cargo build --release` | `gui` (on by default) |
| `postmini-cli.exe` (runner only) | `cargo cli` | `console`, with the default `gui` turned off |

- `cargo cli` is an alias defined in `.cargo/config.toml` for
  `cargo build --release --no-default-features --features console --target-dir target-cli`.
  It uses its own target directory, so the GUI and CLI builds don't rebuild each other's dependencies.
- The GUI dependencies (eframe, egui, egui_extras, image, rfd) are optional and belong to the `gui` feature, so the CLI
  build doesn't compile them at all; `postmini-cli` contains no GUI toolkit, fonts or image decoders.
- Cargo features can only be added, never removed, so `--features console` on its own would still compile the GUI
  dependencies. `src/main.rs` therefore stops the build with an error that points to `cargo cli`, both for this and for
  a build with neither feature.
- eframe is used with `default-features = false`; its `clipboard` feature must stay in the list. Without it egui falls
  back to an app-internal clipboard: Ctrl+V only sees text copied inside postmini, and Copy never reaches Windows.

Cross-compiling from Linux to Windows (mingw-w64):
```
cargo build --release --target x86_64-pc-windows-gnu --config 'target.x86_64-pc-windows-gnu.linker="x86_64-w64-mingw32-gcc"'
cargo cli --target x86_64-pc-windows-gnu --config 'target.x86_64-pc-windows-gnu.linker="x86_64-w64-mingw32-gcc"'
```

Tests: `cargo test` (the `ws_echo` test is `--ignored` and needs a running WebSocket echo server; the `openapi` test
reads `examples/petstore.yaml`). The CLI build is checked with `cargo check --no-default-features --features console`.

The release profile optimizes for size (`opt-level = "s"`); only the libraries that do real work on every request
(QuickJS, serde_json, compression, hashing) stay at `opt-level = 3` - see `Cargo.toml`.

## Network layer - what makes it fast

- **Connection reuse (keep-alive)**: connections to remote servers stay open (max. 90 s, 12 connections), so repeated
  requests don't pay for the DNS + TCP + TLS handshake again. On a reused connection the DNS/TCP/TLS time is 0.
  If the server has closed it in the meantime, the request is automatically sent on a new connection. For local
  (loopback) servers there is intentionally no keep-alive (`Connection: close`): connecting is free there, while simple
  development servers (e.g. Python `http.server`) would wait for a delayed ACK on every response over a reused connection.
- **Parallel address attempts**: when a name resolves to several addresses (typically `localhost` -> `::1`, then
  `127.0.0.1`), they are tried in parallel with a short head start rather than one after another. On Windows, with a
  server listening only on IPv4, the rejection of `::1` alone cost ~2 seconds on every request.
- **System proxy cache**: the Windows proxy settings (`reg.exe`) are not read per request but once, then refreshed in
  the background every 30 s (a proxy change takes effect with that much delay).
- **TLS**: the configuration (including the root certificate store and the session cache) is reused; the certificate
  store is loaded in the background at startup.

## Examples / testing

`examples/` — `selftest.postman_collection.json` (20 requests, 40+ assertions: scripts, auth, cookies, redirects, gzip,
chunked, multipart, GraphQL, XML, sendRequest, setNextRequest …), `env.json`, `data.csv`, `upload.txt`,
`petstore.yaml` (OpenAPI), and `test_server.py` (a postman-echo-like local server, HTTP 8765 + HTTPS 8766).

```
python examples\test_server.py
bin\postmini-cli.exe run examples\selftest.postman_collection.json -e examples\env.json -d examples\data.csv -k --working-dir examples
```
The "Expected failure" test fails on purpose.

## Project structure

```
src/model.rs      Postman Collection v2.1 data model (preserves unknown fields)
src/vars.rs       variable scopes, {{}} resolution, dynamic variables (a test checks that every one resolves)
src/http.rs       custom HTTP/1.1 client (rustls, proxy, SOCKS5, redirects, cookies, gzip/deflate/br, timings)
src/auth.rs       all auth methods + OAuth2 token retrieval
src/prepare.rs    request preparation (body modes, multipart, default headers)
src/script.rs     QuickJS sandbox, reused engine
js/prelude.js     JavaScript implementation of the pm API
js/lib/           embedded chai, lodash, crypto-js, moment, ajv, tv4 (MIT)
src/runner.rs     request lifecycle and Collection Runner
src/cli.rs        newman-compatible CLI (JSON / JUnit reports)
src/importer.rs   cURL, Postman v1, OpenAPI/Swagger import
src/codegen.rs    code generation
src/mock.rs       local mock server
src/ws.rs         WebSocket client
src/storage.rs    workspace storage
src/main.rs       entry point: GUI, or the runner (`run ...` / `console` build)
src/ui/           egui interface (only in the `gui` build)
.cargo/config.toml  the `cargo cli` alias
```
