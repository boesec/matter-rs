"""A matter.js controller gives the service an update of itself.

``matter-rs run`` in bridge mode, built with the self-update, is commissioned by a matter.js
controller that is an OTA provider too (``containers/matterjs/ota-provider.mjs``): a provider
of another stack asks, offers, serves the file and is told how it went. The rules of the
service are tested in its crate against a simulated provider, and the helper that installs in
tests of its own; here the helper is a stand-in (``harness/selfupdate.py``), and the image has
to arrive where the helper takes it, byte for byte. In file order:

With ``confirm = "administrator"``, where the agreement of matter.js' user is the confirmation:

1. the node shows the requestor cluster, and a provider whose user agreed to nothing offers
   nothing;
2. an image signed with a key the helper does not trust is downloaded, refused and never
   handed over;
3. an image that is not newer is not even downloaded, and one that says so only inside, in the
   signed part, is refused after the download;
4. a good image is handed over unchanged; the service comes back as the new version, gives its
   sign of life, and tells matter.js that it is updated. matter.js has seen every state.

With ``confirm = "local"``, where the node asks its own operator:

5. an offer waits here until it is confirmed. matter.js lets a node with a confirmation of its
   own download an image its user did not agree to, and then tells it to drop it
   (``applyUpdateRequest`` looks at its own user's agreement alone): nothing is handed over;
6. with both agreements the image is handed over, and a helper that goes back to the old
   version is the end matter.js sees: the node is idle and runs what it ran;
7. switched off, the node does not show the requestor cluster any more.
"""

from __future__ import annotations

import logging
import shutil
import tempfile
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import pytest

from harness.config import HarnessConfig
from harness.controllerservice import wait_for
from harness.docker import docker_available, image_present
from harness.otaimage import OtaImage
from harness.pairing import manual_pairing_code
from harness.process import HarnessError
from harness.redact import Redactor
from harness.selfupdate import (
    NEXT_VERSION,
    PRODUCT_ID,
    THIS_VERSION,
    VENDOR_ID,
    ImageMaker,
    MatterjsProvider,
    SigningKey,
    UpdatingService,
    build_next_service,
    build_self_update_binary,
    self_update_section,
    software_version,
)

# The builds of the binaries run inside the first scenario's setup when none is named.
pytestmark = [pytest.mark.docker, pytest.mark.timeout(3600)]

ADMINISTRATOR_PORT = 5596
ADMINISTRATOR_PROVIDER_PORT = 5597
ADMINISTRATOR_DISCRIMINATOR = 0x0E1
LOCAL_PORT = 5598
LOCAL_PROVIDER_PORT = 5599
LOCAL_DISCRIMINATOR = 0x1E2
REQUESTOR_CLUSTER = 0x002A
# The version of the images that are refused: newer than what runs, older than the next one.
REFUSED_VERSION = "0.5.0"
COMMISSION_TIMEOUT = 180.0
# A question, a transfer and the checks.
UPDATE_TIMEOUT = 180.0


@dataclass
class World:
    """What both halves share: the programs, the images and the keys."""

    config: HarnessConfig
    redactor: Redactor
    logger: logging.Logger
    binary: Path
    next_binary: Path
    images: Path
    maker: ImageMaker
    key: SigningKey

    def publish(self, image: Path | bytes, name: str) -> str:
        """Put an image where matter.js finds it."""
        data = image.read_bytes() if isinstance(image, Path) else image
        file = self.images / name
        file.write_bytes(data)
        file.chmod(0o644)
        return name


@dataclass
class Pair:
    """A service and its provider."""

    service: UpdatingService
    provider: MatterjsProvider

    def ended(self, before: Any, what: str) -> dict[str, Any]:
        """Wait until an attempt ended that is not the one of ``before``; returns its end."""

        def over() -> dict[str, Any] | None:
            status = self.service.status()
            return status["last"] if status["last"] != before and status["state"] == "idle" else None

        return wait_for(what, over, UPDATE_TIMEOUT)

    def nothing_handed_over(self) -> None:
        assert not self.service.helper.handed_over(), "the image lies where the helper takes it"


def unavailable(config: HarnessConfig, message: str) -> None:
    """Skip, or fail when the run requires every counterpart."""
    if config.require_docker:
        pytest.fail(message)
    pytest.skip(message)


@pytest.fixture(scope="module")
def world(config: HarnessConfig, redactor: Redactor, harness_logger: logging.Logger):
    if not docker_available():
        unavailable(config, "Docker is not available; the provider runs in a container")
    if not image_present(config.matterjs_image):
        unavailable(config, f"image not present locally, build it first (see README): {config.matterjs_image}")
    directory = Path(tempfile.mkdtemp(prefix="interop-self-update-"))
    images = directory / "images"
    images.mkdir()
    # The container reads it with a user of its own.
    directory.chmod(0o711)
    images.chmod(0o755)
    try:
        try:
            binary = build_self_update_binary(harness_logger).binary
            next_binary = build_next_service(binary, harness_logger)
            maker = ImageMaker(directory / "made", harness_logger)
        except HarnessError as error:
            unavailable(config, str(error))
            raise
        yield World(config, redactor, harness_logger, binary, next_binary, images, maker, maker.key("trusted"))
    finally:
        shutil.rmtree(directory, ignore_errors=True)


@pytest.fixture(scope="module")
def pair(world: World):
    """Makes a service with a confirmation setting and the provider that commissioned it."""
    made: list[Pair] = []
    directories: list[Path] = []

    def make(confirm: str, port: int, discriminator: int, provider_port: int) -> Pair:
        work_dir = Path(tempfile.mkdtemp(prefix=f"interop-self-update-{confirm}-"))
        directories.append(work_dir)
        logs = world.config.logs_dir / f"self-update-{confirm}"
        service = UpdatingService(
            world.binary,
            world.config,
            work_dir,
            logs,
            world.redactor,
            world.logger,
            port=port,
            discriminator=discriminator,
            keys=(world.key.identifier,),
            sections=self_update_section(confirm),
        )
        provider = MatterjsProvider(
            world.config,
            world.images,
            logs,
            world.redactor,
            world.logger,
            component=f"ota-provider-{confirm}",
            port=provider_port,
        )
        both = Pair(service, provider)
        made.append(both)
        service.start()
        provider.start(world.config.ready_timeout)
        code = manual_pairing_code(world.config.passcode, discriminator)
        world.redactor.add_secret(code)
        provider.step("commission", code, timeout=COMMISSION_TIMEOUT)
        return both

    yield make
    for both in made:
        both.provider.stop()
        both.service.stop()
    for directory in directories:
        shutil.rmtree(directory, ignore_errors=True)


PairMaker = Callable[[str, int, int, int], Pair]


@pytest.fixture(scope="module")
def administrator(pair: PairMaker) -> Pair:
    return pair("administrator", ADMINISTRATOR_PORT, ADMINISTRATOR_DISCRIMINATOR, ADMINISTRATOR_PROVIDER_PORT)


@pytest.fixture(scope="module")
def local(pair: PairMaker) -> Pair:
    return pair("local", LOCAL_PORT, LOCAL_DISCRIMINATOR, LOCAL_PROVIDER_PORT)


def test_nothing_is_offered_without_the_agreement_of_the_administrator(world: World, administrator: Pair) -> None:
    service, provider = administrator.service, administrator.provider
    assert REQUESTOR_CLUSTER in provider.servers(), "the node does not show that it takes updates"
    status = service.status()
    assert (status["enabled"], status["confirm"], status["state"]) == (True, "administrator", "idle")
    assert status["installed"]["version"] == software_version(THIS_VERSION)

    image = world.publish(world.maker.image(NEXT_VERSION, world.key), "unwanted.ota")
    provider.step("store", image)
    since = provider.step("announce")
    provider.process.wait_for(
        rf"^ota-provider: asked by version {software_version(THIS_VERSION)} consent false$", UPDATE_TIMEOUT, since
    )
    provider.process.wait_for(r"^ota-provider: answered NotAvailable$", UPDATE_TIMEOUT, since)
    wait_for("the node is idle again", lambda: service.status()["state"] == "idle", UPDATE_TIMEOUT)
    administrator.nothing_handed_over()
    assert service.status()["last"] is None

    # As the default provider it is asked when the operator says so.
    code, refused = service.command("check")
    assert (code, refused["error"]["code"]) == (1, "no_provider")
    provider.step("default")
    wait_for("the node knows its default provider", lambda: service.status()["providers"], 30.0)
    since = provider.process.mark()
    code, _ = service.command("check")
    assert code == 0
    provider.process.wait_for(r"^ota-provider: answered NotAvailable$", UPDATE_TIMEOUT, since)
    wait_for("the node is idle again", lambda: service.status()["state"] == "idle", UPDATE_TIMEOUT)
    administrator.nothing_handed_over()


def test_an_image_signed_with_an_unknown_key_is_never_handed_over(world: World, administrator: Pair) -> None:
    service, provider = administrator.service, administrator.provider
    stranger = world.maker.key("stranger")
    provider.step("store", world.publish(world.maker.image(REFUSED_VERSION, stranger), "stranger.ota"))
    before = service.status()["last"]
    since = provider.step("offer", str(software_version(REFUSED_VERSION)))

    last = administrator.ended(before, "the image with the unknown key is refused")
    assert (last["result"], last["reason"]) == ("refused", "unknown key"), f"ended as {last}"
    assert last["version"] == software_version(REFUSED_VERSION)
    administrator.nothing_handed_over()
    provider.process.wait_for(r"^ota-provider: node is Downloading$", 30.0, since)
    provider.process.wait_for(r"^ota-provider: node is Idle$", 30.0, since)
    # It never asked whether it may apply it.
    assert not [line for line in provider.said(since) if line.startswith(("apply", "applied"))]


def test_an_image_that_is_not_newer_is_never_handed_over(world: World, administrator: Pair) -> None:
    service, provider = administrator.service, administrator.provider
    same = world.maker.image(THIS_VERSION, world.key)

    # matter.js offers nothing of the kind by itself; here it is made to. The node finds the
    # number in the offer, and fetches nothing.
    provider.step("store", world.publish(same, "same.ota"))
    provider.step("insist", "on")
    before = service.status()["last"]
    since = provider.step("announce")
    provider.process.wait_for(r"^ota-provider: answered UpdateAvailable$", UPDATE_TIMEOUT, since)
    wait_for("the node is idle again", lambda: service.status()["state"] == "idle", UPDATE_TIMEOUT)
    provider.step("insist", "off")
    assert "node is Downloading" not in provider.said(since)
    assert service.status()["last"] == before
    administrator.nothing_handed_over()

    # The same signed description and package in a file that claims to be newer.
    disguised = OtaImage(
        vendor_id=VENDOR_ID,
        product_id=PRODUCT_ID,
        software_version=software_version(REFUSED_VERSION),
        software_version_string=REFUSED_VERSION,
        payload=payload_of(same.read_bytes()),
    )
    provider.step("store", world.publish(disguised.build(), "disguised.ota"))
    since = provider.step("offer", str(software_version(REFUSED_VERSION)))
    last = administrator.ended(before, "the disguised image is refused")
    assert (last["result"], last["reason"]) == ("refused", "wrong version"), f"ended as {last}"
    administrator.nothing_handed_over()
    assert not [line for line in provider.said(since) if line.startswith(("apply", "applied"))]


def payload_of(image: bytes) -> bytes:
    """What follows the header of an image file."""
    header_size = int.from_bytes(image[12:16], "little")
    return image[16 + header_size :]


def test_an_agreed_image_is_handed_over_unchanged_and_the_end_is_reported(world: World, administrator: Pair) -> None:
    service, provider = administrator.service, administrator.provider
    image = world.maker.image(NEXT_VERSION, world.key)
    number = software_version(NEXT_VERSION)
    provider.step("store", world.publish(image, "next.ota"))
    since = provider.step("offer", str(number))

    taken = service.helper.take(NEXT_VERSION, UPDATE_TIMEOUT)
    assert taken == image.read_bytes(), "the image that was handed over is not the one matter.js has"
    provider.process.wait_for(rf"^ota-provider: apply version {number}: Proceed$", 30.0, since)
    provider.process.wait_for(r"^ota-provider: node is Applying$", 30.0, since)
    assert service.status()["state"] == "applying"

    service.helper.watches()
    service.start_next(world.next_binary)
    alive = service.helper.sign_of_life(60.0)
    assert alive == f"nonce={service.helper.NONCE}\nversion={NEXT_VERSION}\n"
    assert not [line for line in provider.said(since) if line.startswith("applied")], (
        "matter.js was told before the helper had made the update final"
    )
    service.helper.ends("installed", NEXT_VERSION)
    provider.process.wait_for(rf"^ota-provider: applied version {number}$", UPDATE_TIMEOUT, since)
    wait_for("the node is idle again", lambda: service.status()["state"] == "idle", 60.0)

    status = service.status()
    assert status["installed"]["version"] == number
    assert status["last"]["result"] == "installed"
    provider.process.wait_for(r"^ota-provider: node is Idle$", UPDATE_TIMEOUT, since)
    states = [line for line in provider.said(since) if line.startswith("node is ")]
    for state in ("Querying", "Downloading", "Applying", "Idle"):
        assert f"node is {state}" in states, f"matter.js did not see {state}: {states}"
    # Asked again, the provider has nothing for the version that runs now.
    since = provider.step("announce")
    provider.process.wait_for(rf"^ota-provider: asked by version {number} consent false$", UPDATE_TIMEOUT, since)
    provider.process.wait_for(r"^ota-provider: answered NotAvailable$", UPDATE_TIMEOUT, since)


def test_an_offer_waits_for_the_operator_and_matterjs_wants_its_own_agreement_too(world: World, local: Pair) -> None:
    service, provider = local.service, local.provider
    number = software_version(NEXT_VERSION)
    provider.step("store", world.publish(world.maker.image(NEXT_VERSION, world.key), "local.ota"))
    since = provider.step("announce")
    provider.process.wait_for(
        rf"^ota-provider: asked by version {software_version(THIS_VERSION)} consent true$", UPDATE_TIMEOUT, since
    )
    status = wait_for(
        "the offer waits for its confirmation",
        lambda: (status := service.status())["state"] == "waiting-for-consent" and status,
        UPDATE_TIMEOUT,
    )
    assert status["offer"]["version"] == number
    provider.process.wait_for(r"^ota-provider: node is DelayedOnUserConsent$", 30.0, since)
    assert "node is Downloading" not in provider.said(since)
    code, refused = service.command("install", REFUSED_VERSION)
    assert (code, refused["error"]["code"]) == (1, "unknown_offer")

    code, _ = service.command("install", NEXT_VERSION)
    assert code == 0
    last = local.ended(None, "matter.js has the image dropped")
    provider.process.expect_pattern(rf"^ota-provider: apply version {number}: Discontinue$")
    assert (last["result"], last["reason"]) == ("discarded", "discarded by the provider"), f"ended as {last}"
    local.nothing_handed_over()


def test_with_both_agreements_the_image_is_handed_over_and_the_way_back_is_reported(world: World, local: Pair) -> None:
    service, provider = local.service, local.provider
    number = software_version(NEXT_VERSION)
    image = world.maker.image(NEXT_VERSION, world.key)
    provider.step("store", world.publish(image, "agreed.ota"))
    since = provider.step("offer", str(number))
    wait_for("the offer waits", lambda: service.status()["state"] == "waiting-for-consent", UPDATE_TIMEOUT)
    local.nothing_handed_over()
    code, _ = service.command("install", str(number))
    assert code == 0
    assert service.helper.take(NEXT_VERSION, UPDATE_TIMEOUT) == image.read_bytes()
    provider.process.wait_for(r"^ota-provider: node is Applying$", 30.0, since)

    # The new version did not start; the old one runs again.
    before = service.status()["last"]
    service.helper.ends("rolled back", NEXT_VERSION, "did not start")
    last = local.ended(before, "the helper went back")
    assert (last["result"], last["reason"]) == ("rolled back", "did not start")
    provider.process.wait_for(r"^ota-provider: node is Idle$", 60.0, since)
    assert not [line for line in provider.said(since) if line.startswith("applied")]
    # That version is not fetched again.
    since = provider.step("offer", str(number))
    wait_for("the offer waits again", lambda: service.status()["state"] == "waiting-for-consent", UPDATE_TIMEOUT)
    code, _ = service.command("install", str(number))
    assert code == 0
    last = local.ended(last, "the version that failed is refused")
    assert (last["result"], last["reason"]) == ("refused", "failed before")
    assert "node is Downloading" not in provider.said(since)


def test_switched_off_the_node_shows_no_requestor(local: Pair) -> None:
    service, provider = local.service, local.provider
    assert REQUESTOR_CLUSTER in provider.servers()
    code, _, _ = service.terminate()
    assert code == 0
    service.set_sections("")
    service.start()
    wait_for(
        "matter.js sees the node without the requestor cluster",
        lambda: REQUESTOR_CLUSTER not in provider.servers(),
        UPDATE_TIMEOUT,
    )
    assert service.status()["reason"] == "not-configured"
    with pytest.raises(HarnessError, match="no requestor cluster"):
        provider.step("announce")
