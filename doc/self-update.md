# Updates of matter-rs itself over Matter

A matter-rs node can take a newer release of matter-rs the way any Matter device takes its
firmware: an ecosystem or another controller it is paired with offers the release, the node
downloads it, and it is installed. This page describes the side of the service. It needs a
build with the Cargo feature `self-update` (off by default, and in no release package yet):

```sh
cargo build --release --features self-update
```

## Who does what

- **The service** (`matter-rs`) asks the providers, downloads an offered image into
  `self-update/` in its state directory, looks at it, and gives it the name the update helper
  waits for. It never changes its program, and has no right to.
- **The update helper** (`matter-rs-update`, run as root by a unit of its own) checks the
  signature of the image against the keys it was built with, installs the package, starts the
  service again, and goes back to the version before when the new one does not say that it is
  alive. It trusts nothing the service says.

Only releases signed with a release key are installed, and only newer ones.

All of this is for Linux, where the packages and the update helper are. On another system a
build with the feature reads the section and says that there are no packages for it
(`no-packages`).

## Two switches

The node takes updates only when both are on:

1. `[self_update] enabled = true` in the configuration (see the
   [configuration reference](config.md)), and
2. the update helper, which root switches on with `sudo matter-rs-update enable`.

With only the first, the service starts as always, says in its log why the node takes no
updates, and `matter-rs self-update status` says the same. The service reads the switch of the
helper when it starts: after `matter-rs-update enable`, restart the service.

A start without updates also makes the node forget the default providers its ecosystems wrote:
a start with either switch off, with the helper not ready, or with the helper's status file
missing or unreadable. The cluster that holds them is not on the node then, and what it kept is
removed. Once both switches are on again the list is empty, so `check` and the daily check ask
nobody. A check then comes only when a provider announces itself or when an ecosystem writes
its provider again.

The service reads what the helper says about itself from
`/var/lib/matter-rs-update/status.json`. The environment variable `MATTER_RS_UPDATE_STATUS`
names another file; that changes what the service believes about the helper, and nothing about
what the helper installs.

## Whose confirmation counts

`self_update.confirm` decides:

- **`"administrator"`** (the default): the node tells a provider that it cannot ask anybody.
  A provider then offers only what its own user agreed to, so the install button of an
  ecosystem is the confirmation, and nothing is asked here. A provider that leaves the
  confirmation to the node all the same is not a confirmation: nothing is installed.
- **`"local"`**: the node tells a provider that it asks itself. An offer is only shown, and
  installed when it is confirmed at this service:
  `matter-rs self-update install <version>` installs the offer that is shown, and
  `matter-rs self-update allow` opens a window (15 minutes, or `--minutes`) in which whatever
  is offered is installed; the window closes with the first installation.

`install` asks the provider again before anything is fetched. When it offers another version
by then, nothing is installed and the new offer is the one that is shown.

## The command line

```text
matter-rs self-update status
matter-rs self-update check
matter-rs self-update allow [--minutes N]
matter-rs self-update install <version>
matter-rs self-update cancel
```

`status` prints the installed version, whether the node takes updates and why not, the state
of an update, the providers the ecosystems named, an offer that waits for a confirmation, how
the last attempt ended and what the update helper says about itself. `check` asks the
providers now; by itself the service asks them shortly after its start and then once a day
(`self_update.check`), and a provider that announces itself at once.

The providers are asked one after the other, and a round ends at the first offer. Those it did
not get to keep their turn, whatever becomes of that offer:

- When the offer ends (installed and failed in the helper, refused, cancelled), they are asked
  right after it.
- While the offer waits for its confirmation they are left alone, so that it is not replaced
  the moment it is shown. They are asked at the next daily check, before the provider whose
  offer waits. What one of them offers then is the offer that is shown.

A provider that only announced itself is asked once.

`cancel` ends what is under way in every state, drops the offer that waits and closes the
window. Only an image the update helper has taken cannot be taken back; the command says so.

The command works in bridge and in controller mode, as root or as the user of the service;
`--json` prints the answer as JSON. The [management API](mgmt-api.md#updates-of-the-service-itself)
offers the same under `/api/v1/self-update`, with the token.

## What an update goes through

| State | Meaning |
|---|---|
| `idle` | Nothing is going on |
| `querying` | A provider is being asked |
| `delayed-on-query` | A provider was busy and is asked again when it said |
| `waiting-for-consent` | An offer waits for its confirmation here (`confirm = "local"`) |
| `downloading`, `checking` | The image is fetched, then looked at |
| `delayed-on-apply` | The provider said "not yet" when it was asked whether the image may be applied; it is asked again, for a day at most |
| `applying` | The image is with the update helper, or about to be |
| `rolling-back` | The helper went back to the version before |

The same states are shown to the administrators of the node in the OTA Software Update
Requestor cluster.

Before an image is handed over, the service checks what it can: that it is an update of
matter-rs for this machine's architecture, the version the provider offered, newer than what
runs, with a way back, not a version that failed here before, and that the package has the
size and the digest its signed description states. A build that has the release keys checks
the signatures as well; the helper checks everything again in any case. What is refused is
shown with its reason (`wrong version`, `wrong architecture`, `not newer`, `no way back`,
`failed before`, `unknown key`, `bad signature`, `digest mismatch`, `size mismatch`, ...) as
the last attempt in `status`.

After the restart the new version tells the helper that it is alive, and once the helper has
made the update final it tells the provider that it runs the new version. When the helper went
back, `status` of the old version shows `rolled back` with the helper's reason, and that
version is not fetched again until `matter-rs-update forget-failed` says so.

## Together with the updates of devices

In controller mode the same node gives its devices their firmware. The two never overlap where
it would hurt: an image of the service is handed over only when no device is being updated,
and no update of a device begins from then until the service knows how its own update ended
(`update_in_progress`).

## What is kept, and from whom

- A provider is named by the index of its fabric on this node, and an index is given to the
  next fabric when a fabric is removed. An offer that waits, and the record of an update that
  was handed over, therefore keep what identifies the fabric and are dropped when the index
  stands for another fabric by the time they are used. The same holds inside one attempt, which
  can wait for its provider for a day: who offered is noted when the offer comes and compared
  before every later question to the provider and before the image is handed over, and the
  attempt ends with `fabric removed` when it is another fabric by then. No token of one
  ecosystem is ever sent to another.
- The token a provider gives with its offer is in no log line, no answer of the command line
  or the API and no `Debug` output. It is kept in `self-update/pending.json` in the state
  directory, which only the user of the service can read, until the update has ended.

## Not there yet

An installation cannot be started over MQTT: `self_update.mqtt_start` is read and checked, and
`true` gives a warning that it has no effect yet.
