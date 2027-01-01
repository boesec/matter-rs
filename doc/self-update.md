# Updates of matter-rs itself over Matter

A matter-rs node can take a newer release of matter-rs the way any Matter device takes its
firmware: an ecosystem or another controller it is paired with offers the release, the node
downloads it, and it is installed. The release packages for Debian and Ubuntu carry everything
for it, switched off: nothing is asked, fetched or installed until you switch it on as
described in [Switching it on](#switching-it-on). A build of your own needs the Cargo feature
`self-update` (off by default) and the helper:

```sh
cargo build --release --features self-update
cargo build --release -p matter-rs-updater --bin matter-rs-update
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

## Switching it on

The node takes updates only when two switches are on, and the package installs both of them
off:

1. the update helper, which root switches on, and
2. `[self_update] enabled = true` in the configuration (see the
   [configuration reference](config.md)).

```sh
sudo matter-rs-update enable          # the helper: starts the watch for images
sudoedit /etc/matter-rs/config.toml   # [self_update] enabled = true
sudo systemctl restart matter-rs
matter-rs self-update status          # "takes updates", or the reason why not
```

With only one of them the service starts as always, says in its log why the node takes no
updates, and `matter-rs self-update status` says the same:

| Reason | Meaning |
|---|---|
| `not-configured` | `[self_update] enabled` is not `true` |
| `helper-not-installed` | The helper has never written its status: it is not installed, or `matter-rs-update enable` was never run |
| `helper-not-enabled` | The helper was switched off with `matter-rs-update disable` |
| `helper-not-ready` | The helper cannot install anything here; its own reason is shown, for example `this build has no release key` or that `matter-rs` is not installed as a package |
| `helper-status-unreadable` | The status file of the helper is there and cannot be read |
| `other-state-directory` | The service keeps its state somewhere else than the helper looks ([below](#where-the-image-is-handed-over)) |
| `no-packages` | The system is not Linux |
| `no-requestor` | The node was started without the part that takes updates; restart the service |

**`matter-rs-update enable` does not restart the service.** It is a command of root about the
helper, and the bridge may be in use at that moment; the service goes by the switch from its
next start on, which the command says. `matter-rs-update disable` works the same way: the
watch for images stops at once, so nothing is installed any more, and the service stops
offering itself for updates at its next start.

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

### What is installed for it

| Path | What |
|---|---|
| `/usr/lib/matter-rs/matter-rs-update` | The helper, a program of its own, statically linked and under 2 MB |
| `/usr/sbin/matter-rs-update` | The command for root: `enable`, `disable`, `status`, `forget-failed` |
| `/usr/lib/systemd/system/matter-rs-update.path` | The watch: starts the helper when an image lies where the service hands it over, and while an installation is under way. Not enabled by the package; `enable` and `disable` switch it |
| `/usr/lib/systemd/system/matter-rs-update.service` | Runs the helper once, as root, without a network. Never enabled or started by hand |
| `/var/lib/matter-rs-update/` | The helper's own directory (root, mode 0711), made when it first runs: `status.json` (0644, what the service reads), its journal, the list of versions that failed and the way back while an installation is under way |

The service itself gets nothing new: no capability, no sudo rule, no polkit rule, no write
access outside of its state directory. The unit of the helper has no network
(`PrivateNetwork`, `IPAddressDeny=any`), cannot gain rights (`NoNewPrivileges`), sees no home
directory and no device, and keeps six capabilities, the ones the package manager and the
maintainer scripts need to write files and set their owners. It cannot protect the system
directories from itself: installing a package is writing to them.

A tarball holds the helper and the two units as well, for those who build a package of their
own. Without a package manager there is nothing for the helper to install: it says
`not installed from the package`, and the service takes no updates.

### Where the image is handed over

The helper takes an image from `/var/lib/matter-rs/self-update/offer.ota` and from nowhere
else, whatever the configuration says: a path in a file the service user can write would be a
path the service chooses, and the service is what the helper does not trust. The service makes
`self-update/` in its state directory (mode 0700, its own) when it takes updates, and the
helper tells in its status where it looks. A service whose state directory is another one
(`[state] dir`, or a unit with another `XDG_STATE_HOME`) says `other-state-directory` and
takes no updates. The packages use `/var/lib/matter-rs`.

The helper treats everything there as hostile: it follows no link, takes only a plain file
with one name, of a sensible size, copies it into its own directory before it looks at it, and
never runs the new program as root, not to check the configuration either.

## What the helper does with an image

1. It copies the image and checks it: the signature against the keys it was built with, the
   architecture, that the version is newer, that it has not failed here before, and that the
   way back from it is possible.
2. It builds the way back, the package of the installed version from the files on the disk,
   and lets the new program check the configuration as the user of the service.
3. It installs the package with `dpkg`, which restarts the service, and waits for the new
   version to say that it is alive and to stay up.
4. Then the update is final. When the new version does not start, does not say that it is
   alive, or does not stay up, the helper installs the version before again and remembers the
   one that failed.

An image the helper refuses is removed at once, and the service shows the reason as the end of
that attempt. A helper that fails before it can do even that (its program is broken, or the
system lacks what it needs to take a file safely) is started again every 30 seconds for as long
as the image lies there, not in a tight loop; when it is the image that cannot be removed, the
helper refuses it once and then waits for the service to take it back. The service takes an
image back as soon as it reads the refusal, and after 10 minutes when the helper says nothing at
all (`helper did not take the image`).

Every step is written down first, so a power loss at any point ends in one of the two
versions, installed completely: the watch starts the helper again when the machine is back.
The configuration and the state of the service are never touched. `matter-rs-update status`
prints the helper's status, with how the last attempt ended; `journalctl -u matter-rs-update`
has its log.

## Removing the package, and upgrading by hand

`apt remove matter-rs` switches updates off (the watch is stopped and disabled) and removes the
helper's status; `apt purge` also removes `/var/lib/matter-rs-update`. While the helper is in
the middle of an installation the removal is refused, and says so: wait for it to end. An
upgrade with `apt install ./matter-rs_VERSION_amd64.deb` works as always and keeps the switch
as it is. Installing an older version by hand is possible, too; the helper only goes forward.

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
  is offered is installed; the window closes with the first installation. The
  [web UI](#the-web-ui) and, where it is switched on, [MQTT](#over-mqtt) confirm an offer as well.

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

## The web UI

A build with the [web UI](ui.md#updates-of-matter-rs-itself) has the card "Updates of matter-rs"
on its status page: what runs, why no updates are taken and what to do about it, who offers
which version, the progress, how the last update ended, and everything the command line can do. An
installation is confirmed in a question that names the version. The release packages are built
without the web UI.

## Over MQTT

The state of the updates is on every broker the service is connected to, retained on
`<name>/status/update`, as soon as `[self_update] enabled` is `true`. The
[MQTT contract](mqtt.md#13-updates-of-matter-rs-itself) describes the payload, and the `update`
entity Home Assistant gets with `ha_discovery = true`.

An offered update can be started with its version number on `<name>/set/update`:

```toml
[self_update]
enabled = true
confirm = "local"
mqtt_start = true
```

```sh
mosquitto_pub -t matter/set/update -m 10300
```

- **`mqtt_start` is off by default.** With it, whoever may write to the topic can start the
  update that is offered. Nobody asks again, so limit who may write there in the access rules of
  the broker ([an example](mqtt.md#13-updates-of-matter-rs-itself)). Nothing else can be
  installed that way: the version has to be the one an ecosystem offers at that moment, and the
  update helper checks the signature as always.
- **It needs `confirm = "local"`.** With `"administrator"` the node tells the ecosystems that it
  cannot confirm anything, an offer never waits here, and a start over MQTT is refused like
  `matter-rs self-update install`. The configuration is accepted, and its validation warns that
  `mqtt_start` has no effect. The same warning comes when the updates are switched off and when
  there is no `mqtt` adapter.
- The `set` installs, and nothing more: looking for updates, `allow` and `cancel` are not there.

## Who cannot use this

Where an update cannot be installed, the command line, the web UI and MQTT say why, with the
reasons of the [table above](#switching-it-on); none of them can start one there. These
installations never take updates this way:

- a build without the Cargo feature `self-update`,
- the container image, a tarball and every other installation without the package: there is no
  package for the helper to replace,
- a system other than Linux, and a service that keeps its state in another directory than
  `/var/lib/matter-rs`.

A bridge that is in no ecosystem and has no controller is not offered anything.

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

A provider can have rules of its own about who agrees. matter.js, for example, offers an image to
a node with `confirm = "local"` without its own user's agreement and lets it be downloaded, but
says "discontinue" when the node asks whether it may be applied (`discarded by the provider`).
There the update needs both: the agreement in the controller, and the confirmation here.

After the restart the new version tells the helper that it is alive, and once the helper has
made the update final it tells the provider that it runs the new version. A provider that
answers, even with a refusal because it ended the update when it saw the new version itself, is
not told again; only one that gives no answer is, twice, a minute apart. matter-rs as the
provider listens for that word for up to 10 minutes after it has ended the update. When the helper went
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

## Releases, images and keys

This part is for whoever publishes releases.

An update image is the `.deb` of a release in the Matter OTA file format, with a description
that is signed: package, version, architecture, size and digest of the package, and the oldest
version it can go back to. There is one image per architecture (`amd64`, `arm64`, `armhf`), and
an installation takes only its own; ARMv6 boards have no package
([release packages](builds.md#release-packages)) and so no updates.
`cargo xtask update-image build` makes an image and `cargo xtask update-image verify` checks one
against the keys in the source; `packaging/deb/build-images.sh` does both for the packages of a
release.

- **The keys.** The public keys a release trusts are constants in
  `crates/update-image/src/keys.rs` (`RELEASE_KEYS`). There is no other way to make a helper
  trust a key: no option, no file, no variable. While the list is empty, a helper installs
  nothing and says `this build has no release key`. `cargo xtask update-key new DIR` makes a
  key pair in a directory outside of every repository and prints the line for the source; the
  private key is written to one file and shown nowhere.
- **Two keys from the start.** The signing key is a secret of the release workflow. The
  recovery key is kept offline and signs a release by hand on the day the signing key is lost.
- **The release workflow** (`.github/workflows/release.yml`, job `images`) signs the
  packages of a pushed tag (`amd64`, `arm64` and `armhf`, an image each) with the secret
  `UPDATE_SIGNING_KEY` of the environment `release` and verifies each image against the keys in
  the source, so a key that is not in the source fails the release instead of
  publishing images nobody accepts. Without the secret the job says so and the release has
  packages and tarballs only; an image without a signature is never written. A run started by
  hand signs with a key made in the job, names the files `*.TEST-KEY.ota` and publishes
  nothing: it shows that the job works, and no installation accepts such a file.
- **Pre-releases get no images.** `1.2.0-rc1` has the software version number of `1.2.0`, and
  Matter compares the number.
- **The way back.** `packaging/deb/rollback-floor` names the oldest version a release can go
  back to. Raise it in the release that changes the state or the configuration in a way older
  versions cannot read: an installation older than that is then refused (`no way back`) and
  has to take a release in between first.
- **Changing a key** takes three releases, because an installation only installs what the
  helper it has trusts. Release A trusts the old key. Release B adds the new key to
  `RELEASE_KEYS` and is signed with the old one (and the new one, if you like: set
  `MATTER_RS_UPDATE_SIGNING_KEY_2`). Release C drops the old key and is signed with the new
  one. An installation of A that is offered C refuses it (`unknown key`) and gets there
  through B. Keep B available for as long as installations of A may exist.

### Setting it up, once

The owner of the releases does this, in this order. Until it is done a release says
`no signing key`, succeeds, and has packages and tarballs only.

1. **Create the environment.** In the repository at GitHub: Settings, Environments, New
   environment, named `release`. Under "Deployment branches and tags" choose "Selected
   branches and tags" and add one rule of the kind *tag* with the pattern `v*`. No required
   reviewers: a release needs no approval beyond its tag. Do this before the secret exists.
   GitHub creates an environment that a workflow names and that is not there, without any
   limit; if a tag was pushed before this step, the environment exists already and only
   needs the rule.
2. **Make the two keys**, on a machine you trust, into a directory outside of every
   repository and best on storage that can be taken offline:
   `./scripts/update-key.sh /path/outside/of/git`. It makes `for-github/` (the signing key)
   and `offline-only/` (the recovery key) and prints no private key.
3. **Set the secret in the environment**, not in the repository, where every workflow run
   could read it:
   `gh secret set UPDATE_SIGNING_KEY --env release < /path/outside/of/git/for-github/<name>.secret`
4. **Add the public keys to the source:** the two lines the script printed (the `.public`
   files hold them too) go into `RELEASE_KEYS` in `crates/update-image/src/keys.rs`, and that
   change is merged before the release is tagged. A release signed with a key that is not in
   the source fails in the job `images`, and nothing is published.
5. **Store the recovery key offline:** move `offline-only/` to storage that is not connected
   to anything, keep a second copy in another place, and remove the `.secret` file of the
   signing key from the machine once the secret is set and a copy of it is with the recovery
   key.

`gh workflow run release.yml --ref <branch>` is the dry run: it names no environment and
signs with a key of its own.

The interoperability scenarios ([`tests/interop`](../tests/interop/README.md#the-service-is-updated-itself))
take an update from matter.js and from a second matter-rs, with a stand-in for the helper.

Two tests run the real thing in a container with systemd, with keys made for the run:
`crates/updater/tests/container/run.sh` (the helper against every kind of image, file and power
loss, and a change of the key) and `packaging/deb/test-update.sh` (the package of a release,
a controller that offers updates, the way back and an update to its end; with
`--on root@HOST` on a machine kept for tests instead, where the unit of the helper runs with
every restriction).
