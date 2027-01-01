# Web UI

A web UI for a running matter-rs service: the state of the node and its adapters, the bridged
devices, the pairing QR code, an editor for the configuration file and, in controller mode,
the controller with its nodes. It is a page the service itself serves, and it is optional twice: a build needs the Cargo feature `ui` (off by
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

## Size: leave it out on small systems

The web UI is optional. Where the build has to be as small as possible (small Linux boards, a
small controller), leave it out: everything it does can be done with the configuration file and
the command line. It is off unless the Cargo feature `ui` is given, so a plain build, and one
with `role-controller` alone, has none of it:

```sh
cargo build --profile release-small -p matter-rs                             # no web UI
cargo build --profile release-small -p matter-rs --features role-controller  # controller, no web UI
```

What it costs, measured on 2026-12-28 on `x86_64-unknown-linux-gnu` with the first command above
(the default features, stripped) and the features named here added with `--features`:

| Build | Binary |
|---|---|
| without `ui` | 6,392,576 bytes |
| with `mgmt-api`, without `ui` | 6,967,040 bytes |
| with `ui` (implies `mgmt-api`) | 8,439,168 bytes |

The feature adds 2,046,592 bytes (about 2.0 MB) to the binary, of which 1,472,128 bytes are the web
UI and the rest the management API it needs. Most of that UI share is the embedded
[bundle](#the-bundle), 1,455,342 bytes of files (1,405,627 of them the WebAssembly module). If the
management API is wanted without the pages, build with `--features mgmt-api`. The figures are
those of one revision and change with the code.

## The token

The UI follows the rules of the management API (see
[who may do what](mgmt-api.md#who-may-do-what)):

| | No token configured | Token configured |
|---|---|---|
| Where the service may listen | loopback addresses only | any address |
| Loading the page | browsers on the same machine, addressed as `localhost` or by a loopback address | anyone who reaches the address; the page holds no secret |
| Status, devices, pairing data, the state of the controller and the list of its nodes, reading and validating the configuration and the devices file, the forms | open in that browser | after entering the token |
| Pairing QR code and manual code, opening and closing the commissioning window, the ecosystems of the bridge, saving the configuration or the devices file, reloading the service, the updates of matter-rs itself; on the controller page looking at a node, finding, commissioning, labelling, sharing and removing devices, how they are shown to the outside, lending a Bluetooth radio, and everything about Thread networks and the Thread radio but their state | closed (`403 token_required`); the UI says so | after entering the token |

- While the token is missing or wrong, every page says so where its content would be, and
  what to do about it; the page then stops asking until a token is entered.
- Enter the token in the field at the top right. It is kept in the browser's session storage:
  for this tab, until the tab is closed. It is not stored anywhere else, not in a cookie and
  not in the storage that outlives the tab, and "Forget" removes it at once.
- The token is sent to the service the page came from as an `Authorization: Bearer` header and
  to nobody else. There is no cookie, so another web page cannot make the browser act on the
  service in your name.
- The UI never writes the token, a pairing code, the password of a Wi-Fi network, the dataset
  of a Thread network or the address for lending a radio to the browser's console, its storage
  (but for the token as said above) or the address of the page.
- The API has no TLS. Outside the loopback interface the token and the pairing codes travel in
  clear text unless a reverse proxy in front of the service adds TLS; use one on any network
  you do not trust. The UI addresses the API relative to its own address, so it also works
  below a path prefix of such a proxy.

## What it shows and does

| Page | Content |
|---|---|
| Status | The node (running, commissioned, commissioning window, fabrics), every adapter with its health, and the last reload of the configuration with what it changed. Below them [the updates of matter-rs itself](#updates-of-matter-rs-itself). Refreshed every five seconds. |
| Devices | The bridged devices of the running configuration: id, name, kind, adapter, and whether each is reachable, one entry per configured device. A split device (`layout = "split"` and several parts) is marked as split and lists below it the devices its parts are, with their names. Refreshed every five seconds. |
| Controller | Only in controller mode: the state of the controller, its nodes, and [what can be done with them](#the-controller-page). |
| Pairing | Discriminator, vendor and product id, commissioning state, and [the commissioning window](#the-commissioning-window) with its buttons, and [the ecosystems](#the-ecosystems) the bridge is paired with. "Show the pairing code" fetches the codes with the token and draws the QR code in the browser from the payload; they are gone when the page is left or "Hide" is pressed. The service logs every time they are read. A bridge that has only the verifier of its passcode knows no code; the page then says so in place of the button. |
| Adapters | A form per adapter instance (`[adapters.<id>]`): add, change and remove adapters. |
| Device setup | A form per bridged device (`[devices.<id>]`) with its mapping: add, change and remove devices, their parts and the keys of their mappings. |
| Configuration | The configuration file as text, with every secret shown as `"<redacted>"`. |

### Updates of matter-rs itself

The card "Updates of matter-rs" on the status page shows what `matter-rs self-update status`
says, and does what that command does ([self-update.md](self-update.md)). All of it needs the
token.

- **What runs, and whether updates are taken.** When they are not, the card says why and what to
  do about it, for example to run `sudo matter-rs-update enable` on the machine. A build without
  the Cargo feature `self-update` says that it takes no updates of itself.
- **What is offered:** the version, since when, and by whom: the vendor of the ecosystem, the
  label of its fabric and the number of the fabric. "Nothing is offered" is all that can be said
  otherwise; the page never claims that matter-rs is up to date, because nobody says so.
- **Install this update…** asks first, with the version that runs, the new one and who offers it.
  The request names the version that was confirmed. When something else is offered by then,
  nothing is installed, and the page says so.
- **Allow…** lets the first update that is offered in the chosen time (5 minutes to 24 hours) be
  installed without a further question; it asks first as well. The card shows until when, and
  "Close the window for an installation" ends it.
- Both are there only with `self_update.confirm = "local"`. With `"administrator"` an update is
  confirmed in the ecosystem that offers it, which the card says.
- **Ask for updates now** asks the ecosystems. One button ends what is going on: it drops the
  offer or cancels the update. What the update helper has taken cannot be taken back.
- While an update runs the card shows the step and how much of the file is here, every second.
- **The service restarts for an update.** The card then says so, keeps what was said last and goes
  on asking; once the service is back it shows which version runs and how the update ended, and
  nothing of the restart is left. The pages themselves come from the service, so load the page
  again in the browser to get those of the new version.

### The commissioning window

A bridge that is in an ecosystem already accepts its pairing code only while its commissioning
window is open. The pairing page says whether the code is accepted now, and opens and closes the
window beside the button for the code:

- **Open commissioning window** opens it for 3 to 15 minutes, 15 unless another time is chosen.
  It is what `matter-rs commissioning open` does, and it needs the management token. While the
  window is open the page shows the time left and "Close commissioning window".
- **The page follows the bridge.** It asks every five seconds, so a window that was opened or
  closed elsewhere (command line, MQTT, an ecosystem) or that a finished commissioning closed
  shows as it is. The time left is shown for the windows the service opened; for any other it is
  "unknown".
- **A bridge in no ecosystem** opens its window by itself when it starts, and when its last
  ecosystem removed it, in the app of the ecosystem or here. When the time of that window is up
  it is closed like any other and can be opened here.
- **A window with another code.** An ecosystem that shares the bridge opens a window with a code
  of its own. The page then says that the bridge's code is not accepted; opening the window here
  replaces the other one.
- **No free place.** When the bridge is in as many ecosystems as it has places for, the button is
  off and the page says why; the list of ecosystems below it is where to make room.
- While the service does not answer or the node is not running, the state is "unknown" and
  nothing can be opened.

### The ecosystems

With the management token the pairing page lists the ecosystems the bridge is paired with: the
name where the vendor is known for certain (Amazon, Google, Apple, Home Assistant), the vendor id, the fabric id
and the label the ecosystem gave. In controller mode the controller's own fabric is listed too,
marked as this service's own, without a button.

- **Remove** takes the bridge out of an ecosystem, after a question that names it. The ecosystem is
  not told: it may go on showing the devices as unreachable until the bridge is removed there as
  well. When it is the last one the question says so: the bridge is then paired with none and opens
  its commissioning window by itself.
- **Apple has two entries** for one home, Apple Home and Apple Keychain. To leave Apple, remove both.
- **Never the wrong one.** The page sends the ids it showed in the question. When the entry is
  another one by then, nothing is removed and the page says so.
- `matter-rs fabrics` does the same on the command line.

### The configuration editor

On the configuration page:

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

**Saving needs a writable directory.** The service replaces the file with a new one, so its user
needs write access to the directory the file is in. Under the shipped systemd unit
`/etc/matter-rs` is read-only and a save is refused until that is changed; the steps, the owner
and mode of the saved files and what it means for security are in
[saving under systemd](mgmt-api.md#saving-under-systemd).

### The forms

The two form pages edit the same files as the text editor, key by key, and have the same
Validate, Save, Reload and "Load the current version" with the same rules.

- **The fields come from the service.** The UI asks the service for the JSON schema of its
  configuration and for the schemas of the device mappings per adapter kind
  (`GET /api/v1/config/schema`) and draws a field for every key they allow: a text or number
  field, a choice for enumerations and for true or false, a nested group for a table, a list
  for an array, and a choice of alternatives where a key takes several forms (a secret is a
  text, `{ env = ... }` or `{ file = ... }`). Description, limits and default of a field are
  the schema's. A key that a later version of the service adds therefore shows up without a
  new UI, and a key the build of the service does not have is not offered.
- **A mapping follows its adapter.** The fields of a device's `mapping` are those of the kind
  of the adapter the device names; they appear once `adapter` is set to an adapter of the
  configuration.
- **An empty field is an absent key.** Emptying a field removes the key from the file, so the
  service's default applies; the file never gets a made-up value. A table, list or alternative
  that the file does not have is added with "Add", with the keys the schema demands, and
  removed with "Remove".
- **The file is changed in place.** Every edit puts, replaces or removes one value in the
  TOML text. Comments, the order of tables and keys, and the way the rest is written (inline
  tables, tables with headers, arrays of tables) stay as they are. A new adapter or device
  becomes a table with a header of its own (`[devices.lamp]`) after the others of its kind;
  what is new below it is written inline. "The text of the file as it will be saved" under
  the form shows the result before it is saved.
- **Which file.** Adapters are in the configuration file. Devices are edited in the devices
  file when the configuration names one (`devices_file`), which the first save creates if it
  does not exist yet, and in the configuration file otherwise. Devices that stand in the
  configuration file although there is a devices file are edited on the configuration page.
- **What the form cannot show.** A value that is not what the schema describes is shown as
  it is written, can be removed, and is changed on the configuration page. The forms cover
  adapters and devices; the other sections (`[node]`, `[network]`, `[log]`, ...) are edited
  as text.
- **Checked by the service.** The forms check only what was typed against the type of the
  field (a number is a number). Everything else is the loader's: Validate and Save show its
  diagnostics with line and column in the file.

### The controller page

A service in [controller mode](controller.md) has one page more, "Controller". It does what
`matter-rs nodes` does, through the same operations. The page is in the navigation unless
the service says that it is a bridge: a service that wants its token first does not say what it
is, and the page then asks for the token. Its address (`#/controller`) opened on a service that
is a bridge says so. A page that is open while the service restarts shows what the
service said last until it answers again. The UI asks for the mode when it is loaded, when a token is
entered and whenever a page is opened.

- **State:** whether the controller runs and, if not, why; how many nodes it holds and may
  hold, by state; its fabric, its trust roots and the attestation findings it accepts; and what
  went wrong with the ledger or with its stored state. Refreshed every five seconds.
- **Nodes:** id, label, state, and whether what is known of a node is current or the last known.
  With the token given, the column "Firmware" says what there is for each node: up to date, an
  update, a newer version that cannot be installed, an update in progress, no information, not
  known yet. "No information" means that nobody who was asked knows the product, not that it is
  up to date. "Look for firmware updates now" asks for all nodes. "Show" opens a node with its
  endpoints, device types, clusters and the last value of every attribute. Clusters, attributes
  and device types are shown by their ids as Matter writes them (`0x0006`), and a value as the
  API gives it (see [the API](mgmt-api.md#the-controller)): text in quotes, octets and structures
  as JSON. An attribute the device has not reported is "not reported", which is not the same as
  `null`.
- **Label:** sets or clears the controller's own name of the node.
- **Remove** asks first. Then it says what became of the controller's fabric on the device:
  dropped, or possibly still there because the device could not be told, in which case it has
  to be reset to factory settings. "Removed nodes" lists the removals since the start of the
  service.
- **Shown to the outside:** the settings of the node for MQTT and for the ecosystems, with the
  meaning they have in [the controller guide](controller.md#showing-nodes-to-the-outside): its
  topic name, "Show on MQTT", "Allow commands over MQTT", and which parts are bridged on: none,
  all of them (also those the device gets later), or single ones. Every part is listed with its
  endpoint, kind, label and what became of it, and every endpoint that is no part with the
  reason.
  - Nothing is sent before "Save". It reads the settings once more and sends only what was
    changed on the page, so a change made meanwhile on the command line or in another browser
    stays; that holds for each part, too. The change names the version of the settings it was
    made for. If they are changed even between that reading and the change, the service refuses
    it; the page says so, reads the settings again and keeps what was changed in the form, to be
    looked at and saved again. Otherwise the page shows what the service answered.
  - A new topic name and switching bridging off for a part are asked about first, with the old
    and the new name and the parts that disappear from the ecosystems. If the settings change
    elsewhere before the answer, so that something else would happen, the page asks again.
  - What the service refuses is said, and the changes stay in the form: a topic name another
    node has, an endpoint that is no part any more.
  - A part that is switched on is called bridged on only when the service says that it is. One
    that found no room on the node is shown as "not bridged on: no room", with what to do about
    it above the parts, including the least `node.max_endpoints` that has room when the service
    says it; one the bridge refused for another reason as "not bridged on: refused", which the
    [log](controller.md#showing-nodes-to-the-outside) of the service explains. "Not known yet"
    is what the page says until the service knows, for example while the device has not
    reported its values.
- **Firmware** of the node: what it runs, what was found and where (the ledger, or a file of the
  folder), its size and release notes, or why a newer version cannot be installed. See [the
  controller guide](controller.md#firmware-updates).
  - "Install this update…" asks first. The question names the device, the installed and the new version and
    says that going back is usually not possible. It is about the version it names: when another
    one was found meanwhile, the service refuses the request and the page says so.
  - While an update runs the page shows its step and progress and offers to cancel it. The update
    goes on when the page is left. How the last one ended stays readable.
  - "Look for updates now" asks for this node.
  - The address of release notes comes from the vendor. It is a link only when it is an `http` or
    `https` address without credentials, and is shown as text otherwise. The link opens a new
    page that does not learn where it was opened.
- **Share with another ecosystem:** "Open a window" opens a commissioning window on the device
  for 15 minutes, or for 3 to 15 as chosen, and shows its code as digits and as a QR code with
  the time left. The code is made for this window and the service gives it out once, so the
  page has it once: it is gone when the window is closed, when its time is up, when the page is
  left or loaded again and when the token is forgotten, and nothing brings it back. It is in the
  memory of the page only. Leaving the page does not close the window; "Close the window"
  does. When a window is open already, whoever opened it, the page says so and offers to close
  it; it has no code to show for it. If the service did not answer in time, the window may be
  open without its code being known, and closing is offered as well.
- **Administrators of the device:** every controller the device belongs to, with its vendor id,
  fabric id and label; this controller is marked. The list is read from the device when the node
  is opened, after a window was closed or an administrator removed, and with "Read the list
  again". "Remove" takes another administrator off the device after a question that names its
  vendor id, fabric id and label. The request carries the ids of the entry that was shown, and
  the service removes nothing when the device's list has changed meanwhile; the page then says
  so and reads the list again. This controller itself has no such button, and neither has an
  entry whose ids the device does not say. See
  [the controller guide](controller.md#sharing-a-device-with-another-ecosystem).
- **Commission a device:** the pairing code goes into a masked field that is emptied when the
  code is sent; the page keeps no copy. Three boxes say how the device is shown to the outside,
  with the defaults of the command line: "Bridge all parts on to the ecosystems" (off), "Show on
  MQTT" and "Allow commands over MQTT" (both on). While the commissioning runs the page asks for its
  progress every second and shows the steps, what the attestation check found and, at the end,
  the new node or the reason why there is none. It can be cancelled. It goes on when the page is
  closed, and a page that is opened or loaded again finds it, also one that was started on the
  command line.
  - **Where to look** ("On this network and over Bluetooth", "On this network only", "Over
    Bluetooth only") is a choice only while the service can use Bluetooth. Otherwise the page
    says that the device is looked for on the network only, and why.
  - **The network the device is to join** matters only to a device that is found over Bluetooth
    and is on no network yet. The page says what the service hands out when nothing is chosen
    (its default Thread network, the Wi-Fi network of its configuration, or nothing). A Wi-Fi
    network is typed in with name and password, the password in a masked field; both fields are
    emptied when they are sent, and the page keeps no copy. A Thread network is chosen from those
    of this controller.
- **Find devices in pairing mode** lists the devices that announce themselves, with the
  discriminator, vendor and product they announce and whether they were found on the network or
  over Bluetooth. The place to look in is chosen as above. "The usual time" leaves the time to
  the service, which listens longer when Bluetooth is searched too. When Bluetooth was to be
  searched and was not, the page says so with the reason, also when devices were found on the
  network. When nothing was found it says where the service looked.
- **Bluetooth:** whether the service can use it and, if not, why and what to do.
  - **Lending a radio.** A computer nearer to the device can lend its Bluetooth (see [the
    controller guide](controller.md#bluetooth)). "Open the way in" lets such computers in for the
    time chosen, 15 minutes unless another is chosen, and shows the command to run there. The
    command contains a secret address, which the service gives out once: it is shown until its
    time is up, the way in is closed, the page is left or loaded again, or the token is
    forgotten, and nothing brings it back. Opening again makes a new one and ends the old.
  - When the configuration names no address for lending machines, the page puts its own into the
    command and says that it has to be reachable from there. Opened as `localhost`, it leaves a
    gap to fill in.
  - "Close it and disconnect lent radios" ends both at once.
- **Thread networks** this controller can hand to devices, with their channel and ids, which one
  is the default, and whether the key is there; the key itself is never shown.
  - **Import:** the dataset of an existing network goes into a masked field that is emptied when
    it is sent, also when the service refuses it. The names `.` and `..` are refused before
    anything is sent.
  - "Make it the default" chooses the network a device gets when none is named. "Remove" asks
    first and says what is lost: the dataset with the key is deleted here, so that no further
    device can be added to the network from here. Devices in the network stay in it. When the
    Thread radio of the machine is on the network, or the service cannot tell, the question says
    what that means; if the service knows it and the page did not, the page asks once more. See
    [the controller guide](controller.md#thread-networks).
  - "Look for border routers" lists the border routers that announce themselves on the network.
- **Thread radio of this machine** (see [the controller
  guide](controller.md#a-thread-radio-of-this-machine)): its state, the network it is on, and the
  devices it hears. When it is down the page gives the reason; when it is not part of the build
  or not set up, the page says so and offers nothing.
  - **Form a network:** "Look around and form a new network" first shows the Thread networks and
    border routers around, because an existing network is often the better choice. Then name and
    channel are typed in, and a question says what forming means before anything is formed.
  - **Join** puts the radio on one of the networks of this controller.
  - **Leave** asks first and says what is lost: the devices of the network are no longer reached
    through this machine. A network this controller knows stays known here; for one it does not
    know the page says that there is no way back without a copy of the dataset. If the radio is
    on another network by the time of the answer, nothing is sent and the page asks again; if
    only the service knows that yet, it refuses, and the page says that nothing was changed.
  - The service refuses to form or join while the radio is on a network; the page offers it only
    when it is on none.

Bluetooth, lent radios, Thread and the Thread radio are parts a build or a configuration can
lack. What is missing is not offered, and the page says which Cargo feature or which section of
the configuration it needs, as the service tells the two apart; for an older service that does
not, it names both. A service that does not report one of them at all is not said to have
it switched off: it is an older one or a build without it, and the page says that.

What a later service adds (a state, a step, a finding, an error code) is shown by its name, and
what a service does not say is shown as unknown.

Names and labels on this page can come from a device, a border router or another administrator,
who may choose any text. They are shown as text only, and a character that does not show as
itself (a control character, one that changes the direction of the text, one without a width) is
written as a visible escape such as `\u{202e}`, as the command line does. A label can therefore not hide
or rearrange what stands beside it.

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
