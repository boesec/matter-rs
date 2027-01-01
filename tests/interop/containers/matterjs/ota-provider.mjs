// A matter.js controller that commissions one node and is the OTA provider of it, for the
// scenarios in which the service of this repository updates itself. It runs until it is
// stopped and takes its steps as lines on standard input.
//
// Usage (inside the container built from the Dockerfile next to this file, with `docker run -i`):
//   node ota-provider.mjs --storage-path=/state --images=/images --port=5597
//
// Steps, each answered with `ota-provider: <step> done` or `ota-provider: <step> failed: <reason>`:
//   commission <code>   commission the node with the manual pairing code and subscribe to it
//   servers             print the server clusters of the node's root endpoint
//   store <file>        forget every image and take this file of the image directory
//   offer <version>     the user of this controller agrees to the version: announce the provider
//   announce            announce the provider without anybody having agreed to anything
//   default             make this controller the default provider of the node
//   insist on|off       offer the stored image to whoever asks, newer or not, agreed or not
//
// What happens in between is printed as it happens:
//   ota-provider: node is <update state>             the UpdateState of the node, as it reports it
//   ota-provider: asked by version <n> consent <b>   QueryImage, and whether the node can consent
//   ota-provider: answered <status>                  the answer to it
//   ota-provider: apply version <n>: <action>        ApplyUpdateRequest and the answer to it
//   ota-provider: applied version <n>                NotifyUpdateApplied
//
// matter.js would ask the public ledger for updates; it is told to stay offline.

import { createReadStream } from "node:fs";
import { createInterface } from "node:readline";
import { Readable } from "node:stream";

import { Environment, Seconds, Time } from "@matter/main";
import { DescriptorClient } from "@matter/main/behaviors/descriptor";
import { OtaSoftwareUpdateProviderServer } from "@matter/main/behaviors/ota-software-update-provider";
import { OtaSoftwareUpdateRequestorClient } from "@matter/main/behaviors/ota-software-update-requestor";
import {
    GeneralCommissioning,
    OtaSoftwareUpdateProvider,
    OtaSoftwareUpdateRequestor,
} from "@matter/main/clusters";
import { OtaProviderEndpoint } from "@matter/main/endpoints/ota-provider";
import { ControllerBehavior, DclBehavior, Endpoint, ServerNode, SoftwareUpdateManager } from "@matter/main/node";
import { FabricAuthority, FileDesignator, PeerAddress } from "@matter/main/protocol";
import { ManualPairingCodeCodec } from "@matter/main/types";

const vars = Environment.default.vars;
const images = vars.string("images") ?? "/images";
const LABEL = "interop ota provider";
// The product the service announces itself as, which its images are for.
const PRODUCT = { vendorId: 0xfff1, productId: 0x8001 };

function say(text) {
    console.log(`ota-provider: ${text}`);
}

// The stored image that is offered whatever the node runs, while `insist` is on.
let insisted;
let stored;

/** matter.js' provider, which says what it is asked and answers. */
class Provider extends OtaSoftwareUpdateProviderServer {
    async queryImage(request) {
        say(`asked by version ${request.softwareVersion} consent ${request.requestorCanConsent === true}`);
        const answer = await super.queryImage(request);
        say(`answered ${OtaSoftwareUpdateProvider.Status[answer.status]}`);
        return answer;
    }

    async applyUpdateRequest(request) {
        const answer = await super.applyUpdateRequest(request);
        say(`apply version ${request.newVersion}: ${OtaSoftwareUpdateProvider.ApplyUpdateAction[answer.action]}`);
        return answer;
    }

    notifyUpdateApplied(request) {
        say(`applied version ${request.softwareVersion}`);
        return super.notifyUpdateApplied(request);
    }

    checkUpdateAvailable(request, peerAddress) {
        return insisted ?? super.checkUpdateAvailable(request, peerAddress);
    }
}

const node = await ServerNode.create(ServerNode.RootEndpointWithoutGroupcast.with(ControllerBehavior, DclBehavior), {
    id: "interop-ota-provider",
    network: { ble: false, port: vars.number("port") ?? 5540 },
    controller: { adminFabricLabel: LABEL, ble: false },
    commissioning: { enabled: false },
    subscriptions: { persistenceEnabled: false },
    dcl: { offline: true },
});
const fabric = await (await node.env.load(FabricAuthority)).defaultFabric({ adminFabricLabel: LABEL });
const provider = new Endpoint(OtaProviderEndpoint.with(Provider), {
    id: "ota-provider",
    // An image that was put into the storage by hand counts as one for tests. The node hears of
    // the provider when a step says so.
    softwareupdates: { allowTestOtaImages: true, announceAsDefaultProvider: false },
});
await node.add(provider);
await node.start();
const service = await node.act(agent => agent.get(DclBehavior).otaUpdateService);
await service.construction;

function peer() {
    const [found] = node.peers.commissioned;
    if (found === undefined) {
        throw new Error("no node is commissioned");
    }
    return found;
}

function addressOf(found) {
    return PeerAddress({ fabricIndex: found.peerAddress.fabricIndex, nodeId: found.peerAddress.nodeId });
}

/** The endpoint of the node with the requestor cluster, once its structure is known. */
function requestorOf(found) {
    for (const endpoint of found.endpoints) {
        if (endpoint.behaviors.has(OtaSoftwareUpdateRequestorClient)) {
            return endpoint;
        }
    }
    throw new Error("the node has no requestor cluster");
}

async function until(what, seconds, look) {
    for (let waited = 0; waited < seconds * 5; waited++) {
        const found = look();
        if (found) {
            return found;
        }
        await Time.sleep(what, Seconds(0.2));
    }
    throw new Error(`${what}: not within ${seconds} s`);
}

const watched = new WeakSet();

/** Prints the update state of the node from now on. */
function watch(endpoint) {
    const events = endpoint.eventsOf(OtaSoftwareUpdateRequestorClient);
    if (watched.has(events)) {
        return;
    }
    watched.add(events);
    events.updateState$Changed.on(state => say(`node is ${OtaSoftwareUpdateRequestor.UpdateState[state]}`));
}

async function clear() {
    for (const { filename } of await service.find(PRODUCT)) {
        await service.delete({ filename });
    }
    stored = undefined;
    insisted = undefined;
}

const steps = {
    async commission(code) {
        const { shortDiscriminator, passcode } = ManualPairingCodeCodec.decode(code);
        const found = await node.peers.commission({
            shortDiscriminator,
            passcode,
            autoSubscribe: true,
            regulatoryLocation: GeneralCommissioning.RegulatoryLocationType.Outdoor,
            regulatoryCountryCode: "XX",
            // The node under test has test attestation certificates.
            onAttestationFailure: () => true,
            discoveryCapabilities: { ble: false, onIpNetwork: true },
        });
        await until("the structure of the node", 60, () => found.lifecycle.isSeeded);
        say(`commissioned node ${found.peerAddress.nodeId}`);
    },

    async servers() {
        say(`servers ${peer().stateOf(DescriptorClient).serverList.join(",")}`);
    },

    async store(file) {
        await clear();
        const path = `${images}/${file}`;
        const open = () => Readable.toWeb(createReadStream(path));
        const info = await service.updateInfoFromStream(open(), `file://${path}`);
        const designator = await service.store(open(), info, "local");
        stored = {
            newSoftwareVersion: info.softwareVersion,
            newSoftwareVersionString: info.softwareVersionString,
            fileDesignator: new FileDesignator(`ota/${designator.text}`),
            consentRequired: false,
        };
        say(`stored version ${info.softwareVersion}`);
    },

    async offer(version) {
        const found = peer();
        watch(requestorOf(found));
        await provider.act(agent =>
            agent
                .get(SoftwareUpdateManager)
                .forceUpdate(addressOf(found), { ...PRODUCT, targetSoftwareVersion: Number(version) }),
        );
    },

    async announce() {
        const endpoint = requestorOf(peer());
        watch(endpoint);
        await endpoint.commandsOf(OtaSoftwareUpdateRequestorClient).announceOtaProvider({
            providerNodeId: fabric.rootNodeId,
            vendorId: fabric.rootVendorId,
            announcementReason: OtaSoftwareUpdateRequestor.AnnouncementReason.UpdateAvailable,
            endpoint: provider.number,
        });
    },

    async default() {
        const endpoint = requestorOf(peer());
        watch(endpoint);
        await endpoint.setStateOf(OtaSoftwareUpdateRequestorClient, {
            defaultOtaProviders: [
                { providerNodeId: fabric.rootNodeId, endpoint: provider.number, fabricIndex: fabric.fabricIndex },
            ],
        });
    },

    async insist(mode) {
        insisted = mode === "on" ? stored : undefined;
    },
};

say("ready");
for await (const line of createInterface({ input: process.stdin })) {
    const [step, ...rest] = line.trim().split(" ");
    if (!step) {
        continue;
    }
    try {
        if (!Object.hasOwn(steps, step)) {
            throw new Error("no such step");
        }
        await steps[step](...rest);
        say(`${step} done`);
    } catch (error) {
        say(`${step} failed: ${error?.message ?? error}`);
        console.log(error?.stack ?? "");
    }
}
await node.close();
process.exit(0);
