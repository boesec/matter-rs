# Web UI

A web UI for a running matter-rs service: the state of the node and its adapters, the bridged
devices, the pairing QR code, and an editor for the configuration file. It is a page the
service itself serves, and it is optional twice: a build needs the Cargo feature `ui` (off by
default), and the configuration has to enable the management API. It is never required:
everything it does can be done with the configuration file and the command line, and it reads
and writes the same file.

The UI uses the [management API](mgmt-api.md) and nothing else. What it can do is what that
API can do, and who may do it is decided there.

## Switching it on

Build with the feature and enable the management API in the configuration file:

```sh
cargo build --release --features ui
```

```toml
[management]
enabled = true
listen = "127.0.0.1:8080"                       # the default
token = { file = "/etc/matter-rs/mgmt-token" }  # see below
```

The feature `ui` implies `mgmt-api`. The service then logs the address:

```text
web UI served by the management API at http://127.0.0.1:8080/
```

Open that address in a browser. The UI lives under `/`, the API stays under `/api/v1`. A build
without the feature contains nothing of the UI and answers `404` there.

No WebAssembly toolchain is needed to build the service: the built browser application is part
of the repository (see [the bundle](#the-bundle)).

## The token

The UI follows the rules of the management API (see
[who may do what](mgmt-api.md#who-may-do-what)):

| | No token configured | Token configured |
|---|---|---|
| Where the service may listen | loopback addresses only | any address |
| Loading the page | browsers on the same machine, addressed as `localhost` or by a loopback address | anyone who reaches the address; the page holds no secret |
| Status, devices, pairing data, reading and validating the configuration | open in that browser | after entering the token |
| Pairing QR code and manual code, saving the configuration, reloading the service | closed (`403 token_required`); the UI says so | after entering the token |

- Enter the token in the field at the top right. It is kept in the browser's session storage:
  for this tab, until the tab is closed. It is not stored anywhere else, not in a cookie and
  not in the storage that outlives the tab, and "Forget" removes it at once.
- The token is sent to the service the page came from as an `Authorization: Bearer` header and
  to nobody else. There is no cookie, so another web page cannot make the browser act on the
  service in your name.
- The UI never writes the token or a pairing code to the browser's console.
- The API has no TLS. Outside the loopback interface the token and the pairing codes travel in
  clear text unless a reverse proxy in front of the service adds TLS; use one on any network
  you do not trust. The UI addresses the API relative to its own address, so it also works
  below a path prefix of such a proxy.

## What it shows and does

| Page | Content |
|---|---|
| Status | The node (running, commissioned, commissioning window, fabrics), every adapter with its health, and the last reload of the configuration with what it changed. Refreshed every five seconds. |
| Devices | The bridged devices of the running configuration: id, name, kind, adapter, and whether each is reachable. Refreshed every five seconds. |
| Pairing | Discriminator, vendor and product id, commissioning state. "Show the pairing code" fetches the codes with the token and draws the QR code in the browser from the payload; they are gone when the page is left or "Hide" is pressed. The service logs every time they are read. |
| Configuration | The configuration file as text, with every secret shown as `"<redacted>"`. |

The configuration editor:

- **Validate** sends the text to the service, which loads it exactly as it would at its next
  start, and lists the loader's errors and warnings with line and column. A click on a position
  puts the cursor there. Nothing is written.
- **Save** writes the text. The service validates it first and refuses an invalid text with the
  same diagnostics. A secret left as `"<redacted>"` keeps its value in the file; any other
  value replaces it. The previous file is kept beside it as `<name>.bak`.
- **A file that changed meanwhile is never overwritten.** If the file was changed on the
  machine or by another client after the editor loaded it (or the service restarted), the save
  is refused and the editor says so. The text stays in the editor so that the changes can be
  copied; "Load the current version" fetches the file as it is now.
- **Reload the service** applies the file on disk to the running service, as far as a running
  service can apply it (adapters and devices), and shows the report: what was added, removed
  and restarted, what failed, and which keys wait for a restart. Saving alone changes nothing
  in the running node.

Comments, order and formatting of the file are the user's: the editor sends the text as it
stands.

## What the browser is allowed to do

Every file of the UI is served with a content security policy that allows scripts, styles and
requests from the service's own address only, no inline script or style, and no `eval`; the
one exception is compiling the WebAssembly module, which is fetched from the service like any
script:

```text
Content-Security-Policy: default-src 'self'; script-src 'self' 'wasm-unsafe-eval';
    object-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'
```

The page cannot be framed by another page, loads nothing from another server and is not
cached (`Cache-Control: no-store`), so a page always fits the service that served it. The UI
needs a browser with WebAssembly and JavaScript modules (any current browser).

## The bundle

The UI is written in Rust: `crates/ui-core` holds its logic (the client side of the API, the
editor, the QR code) as plain Rust that is tested natively, `crates/ui-app` is the browser
application (Leptos, rendered in the browser) compiled to WebAssembly, and `crates/ui` embeds
the built application into the service.

The built application is committed in `crates/ui/assets/`, so that the service builds from a
fresh clone with nothing but the Rust toolchain. `index.html`, `boot.js`, `style.css` and
`favicon.svg` are written by hand; `app_bg.wasm` and `app.js` are generated:

```sh
rustup target add wasm32-unknown-unknown            # rustup does this from rust-toolchain.toml
cargo install wasm-bindgen-cli --version <the version of wasm-bindgen in Cargo.lock> --locked
cargo xtask ui            # rebuild crates/ui/assets/app_bg.wasm and app.js
cargo xtask ui --check    # compare what the sources build with the committed files
```

After a change to `crates/ui-app` or `crates/ui-core`, or to a dependency of them in
`Cargo.lock`, run `cargo xtask ui` and commit the result with the change. The build is
reproducible (pinned toolchain and dependencies, the `wasm-bindgen` command in the version of
the crate, the paths of the build machine mapped away, and the one export name that still
carries a hash of such a path set to zeros), and CI rebuilds the bundle on Linux and
fails when it differs from the committed one; `cargo xtask ui` tells which version of the
command it needs.
