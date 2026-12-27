// A matter.js controller that forms a group on a node and switches it, for the group scenarios
// of the interop harness. One run does one step and exits; the controller's fabric lives in the
// directory given by --storage-path, so the steps of a scenario share it.
//
// Usage (inside the container built from the Dockerfile next to this file):
//   node group-controller.mjs --step=form --pairing-code=<code> --group=257 --label=Evening \
//        --key-set=417 --epoch-key=<32 hex digits> --members=2,3,5 --storage-path=/state
//   node group-controller.mjs --step=send --command=on --group=257 --key-set=417 \
//        --epoch-key=<32 hex digits> --storage-path=/state
//   node group-controller.mjs --step=view --group=257 --members=2 --storage-path=/state
//   node group-controller.mjs --step=leave --group=257 --members=2 --storage-path=/state
//
// `form` commissions the node with the pairing code, writes the group key set and the group key
// map, lets the group operate the node, and adds the member endpoints to the group. `send`
// sends one On/Off command to the group: a single multicast message that nobody answers.
// `view` asks every member endpoint for the group and prints its name. `leave` takes the
// member endpoints out of the group again.
//
// matter.js does not keep a controller's own group keys across runs, so `send` is given the
// key again. The key is a secret: this script never prints it.
//
// Every step ends with one line `group-controller: <step> done`, or with
// `group-controller: <step> failed: <reason>` and exit code 1.

import { Bytes, Environment, Seconds, Time } from "@matter/main";
import { ControllerBehavior, ServerNode } from "@matter/main/node";
import { AccessControlClient } from "@matter/main/behaviors/access-control";
import { GroupKeyManagementClient } from "@matter/main/behaviors/group-key-management";
import { GroupsClient } from "@matter/main/behaviors/groups";
import { OnOffClient } from "@matter/main/behaviors/on-off";
import { AccessControl, GeneralCommissioning, GroupKeyManagement } from "@matter/main/clusters";
import { FabricAuthority, GroupSession } from "@matter/main/protocol";
import { GroupId, ManualPairingCodeCodec } from "@matter/main/types";

const vars = Environment.default.vars;
const step = vars.string("step");
const LABEL = "interop group controller";
// When the key becomes valid. matter.js takes times as Unix time in microseconds and sends
// them counted from the year 2000, as Matter does: this is 2220000 on the wire.
const EPOCH_START = 946684800000000n + 2220000n;

// matter.js sends every group message with the privacy flag: the message counter and the node
// ids of the header are obfuscated with a key derived from the group key. `--privacy=off`
// makes this controller send group messages without it, as chip-tool does, for a node that
// does not read privacy-enhanced messages. It changes what goes on the wire, so a scenario
// that uses it says so.
if (vars.string("privacy") === "off") {
    Object.defineProperty(GroupSession.prototype, "usePrivacy", { get: () => false });
    console.log("group-controller: group messages are sent without the privacy flag");
}

function fail(reason) {
    console.log(`group-controller: ${step} failed: ${reason}`);
    process.exit(1);
}

function required(name, value) {
    if (value === undefined || value === "") {
        fail(`--${name} is missing`);
    }
    return value;
}

const groupId = GroupId(required("group", vars.number("group")));
const members = (vars.string("members") ?? "")
    .split(",")
    .filter(text => text.length > 0)
    .map(Number);

const node = await ServerNode.create(ServerNode.RootEndpointWithoutGroupcast.with(ControllerBehavior), {
    id: "interop-group-controller",
    network: { ble: false, autoStartCommissionedPeers: false },
    controller: { adminFabricLabel: LABEL, ble: false },
    commissioning: { enabled: false },
    subscriptions: { persistenceEnabled: false },
});
const fabric = await (await node.env.load(FabricAuthority)).defaultFabric({ adminFabricLabel: LABEL });
await node.start();

/** The controller's own side of the group: the key under the key set id, bound to the group. */
async function holdGroupKey() {
    const keySetId = required("key-set", vars.number("key-set"));
    const epochKey = Bytes.fromHex(required("epoch-key", vars.string("epoch-key")));
    await fabric.groups.setFromGroupKeySet(keySet(keySetId, epochKey));
    fabric.groups.groupKeyIdMap.set(groupId, keySetId);
    return { keySetId, epochKey };
}

function keySet(groupKeySetId, epochKey) {
    return {
        groupKeySetId,
        groupKeySecurityPolicy: GroupKeyManagement.GroupKeySecurityPolicy.TrustFirst,
        epochKey0: epochKey,
        epochStartTime0: EPOCH_START,
        epochKey1: null,
        epochStartTime1: null,
        epochKey2: null,
        epochStartTime2: null,
    };
}

/** The one node this controller commissioned, connected and with its structure known. */
async function peer() {
    const [found] = node.peers.commissioned;
    if (found === undefined) {
        fail("no commissioned node in the storage");
    }
    await found.start();
    await seeded(found);
    return found;
}

async function seeded(found) {
    if (found.lifecycle.isSeeded) {
        return;
    }
    const timeout = Time.sleep("seeded", Seconds(60));
    const ready = new Promise(resolve => found.lifecycle.seeded.once(() => resolve(true)));
    if (!(await Promise.race([ready, timeout.then(() => false)]))) {
        fail("the node's structure was not read within 60 s");
    }
    timeout.cancel();
}

async function form() {
    const code = required("pairing-code", vars.string("pairing-code"));
    const groupName = vars.string("label") ?? "";
    const { shortDiscriminator, passcode } = ManualPairingCodeCodec.decode(code);
    const found = await node.peers.commission({
        shortDiscriminator,
        passcode,
        autoSubscribe: false,
        regulatoryLocation: GeneralCommissioning.RegulatoryLocationType.Outdoor,
        regulatoryCountryCode: "XX",
        // The node under test has test attestation certificates.
        onAttestationFailure: () => true,
        discoveryCapabilities: { ble: false, onIpNetwork: true },
    });
    console.log(`group-controller: commissioned node ${found.peerAddress?.nodeId}`);
    await seeded(found);

    const { keySetId, epochKey } = await holdGroupKey();
    await found.act(agent =>
        agent.get(GroupKeyManagementClient).keySetWrite({ groupKeySet: keySet(keySetId, epochKey) }),
    );
    await found.setStateOf(GroupKeyManagementClient, {
        groupKeyMap: [{ groupId, groupKeySetId: keySetId, fabricIndex: fabric.fabricIndex }],
    });
    // The group may operate its members; the controller stays the administrator.
    await found.setStateOf(AccessControlClient, {
        acl: [
            {
                privilege: AccessControl.AccessControlEntryPrivilege.Administer,
                authMode: AccessControl.AccessControlEntryAuthMode.Case,
                subjects: [fabric.rootNodeId],
                targets: null,
                fabricIndex: fabric.fabricIndex,
            },
            {
                privilege: AccessControl.AccessControlEntryPrivilege.Operate,
                authMode: AccessControl.AccessControlEntryAuthMode.Group,
                subjects: [BigInt(groupId)],
                targets: null,
                fabricIndex: fabric.fabricIndex,
            },
        ],
    });
    for (const member of members) {
        const answer = await found.endpoints
            .require(member)
            .act(agent => agent.get(GroupsClient).addGroup({ groupId, groupName }));
        console.log(`group-controller: add-group endpoint ${member} status ${answer.status}`);
        if (answer.status !== 0) {
            fail(`endpoint ${member} answered AddGroup with status ${answer.status}`);
        }
    }
}

async function view() {
    const found = await peer();
    for (const member of members) {
        const answer = await found.endpoints.require(member).act(agent => agent.get(GroupsClient).viewGroup({ groupId }));
        console.log(
            `group-controller: view-group endpoint ${member} status ${answer.status} name ${JSON.stringify(answer.groupName)}`,
        );
    }
}

async function leave() {
    const found = await peer();
    for (const member of members) {
        const answer = await found.endpoints
            .require(member)
            .act(agent => agent.get(GroupsClient).removeGroup({ groupId }));
        console.log(`group-controller: remove-group endpoint ${member} status ${answer.status}`);
        if (answer.status !== 0) {
            fail(`endpoint ${member} answered RemoveGroup with status ${answer.status}`);
        }
    }
}

async function send() {
    const command = required("command", vars.string("command"));
    if (!["on", "off", "toggle"].includes(command)) {
        fail(`unknown command ${command}`);
    }
    await holdGroupKey();
    const group = await node.peers.forAddress(fabric.groupAddressOf(groupId));
    // A group message names no endpoint; the number only says where the client lives here.
    const endpoint = group.endpoints.require(1);
    endpoint.behaviors.require(OnOffClient);
    await endpoint.act(agent => agent.get(OnOffClient)[command]());
    console.log(`group-controller: sent ${command} to group ${groupId}`);
}

try {
    switch (step) {
        case "form":
            await form();
            break;
        case "view":
            await view();
            break;
        case "leave":
            await leave();
            break;
        case "send":
            await send();
            break;
        default:
            fail(`unknown step ${step}`);
    }
    console.log(`group-controller: ${step} done`);
    await node.close();
    process.exit(0);
} catch (error) {
    console.log(`group-controller: ${step} failed: ${error?.message ?? error}`);
    console.log(error?.stack ?? "");
    await node.close().catch(() => undefined);
    process.exit(1);
}
