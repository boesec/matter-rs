// A matter.js on/off light that takes firmware updates: the device of the interop scenarios
// in which the controller under test gives an update (scenarios/test_controller_update.py).
//
// It is the light of device.mjs with an OTA Requestor endpoint beside it. matter.js asks the
// provider, fetches the image over BDX and checks it; what a product has to add is applying
// the image. Here that means: the software version of the image is written to a file in the
// state directory, and the device starts again. It reports the version in that file as its
// SoftwareVersion, 1 when there is none, so the device that comes back runs the version of
// the image, and matter.js tells the provider that the update was applied.
//
// The script is its own supervisor: started plainly it runs itself as a child process and
// starts the child again whenever that exits with the code of an applied image.
//
// Usage (inside the container built from the Dockerfile next to this file):
//   node updatable-light.mjs --passcode=20202021 --discriminator=546 --port=5590 \
//       --storage-path=/state

import { spawn } from "node:child_process";
import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

import { Endpoint, Environment, Seconds, ServerNode, VendorId } from "@matter/main";
import { OtaSoftwareUpdateRequestorServer } from "@matter/main/behaviors/ota-software-update-requestor";
import { OnOffLightDevice } from "@matter/main/devices/on-off-light";
import { OtaRequestorEndpoint } from "@matter/main/endpoints/ota-requestor";

// The exit code of a device that applied an image and wants to be started again.
const APPLIED = 75;
const CHILD = "INTEROP_UPDATABLE_LIGHT_CHILD";

if (process.env[CHILD] === undefined) {
    await supervise();
} else {
    await serve();
}

// Runs the device as a child process, again for as long as it applies images.
async function supervise() {
    for (;;) {
        const child = spawn(process.execPath, [fileURLToPath(import.meta.url), ...process.argv.slice(2)], {
            stdio: "inherit",
            env: { ...process.env, [CHILD]: "1" },
        });
        const forward = signal => child.kill(signal);
        process.on("SIGINT", forward);
        process.on("SIGTERM", forward);
        const code = await new Promise(resolve => child.on("exit", (code, signal) => resolve(signal ? 1 : code)));
        process.off("SIGINT", forward);
        process.off("SIGTERM", forward);
        if (code !== APPLIED) {
            process.exit(code ?? 1);
        }
        console.log("interop-dut: starting again with the applied image");
    }
}

async function serve() {
    const vars = Environment.default.vars;

    const passcode = vars.number("passcode") ?? 20202021;
    const discriminator = vars.number("discriminator") ?? 3840;
    const port = vars.number("port") ?? 5540;
    const vendorId = vars.number("vendorid") ?? 0xfff1;
    const productId = vars.number("productid") ?? 0x8000;
    const storagePath = vars.string("storage.path") ?? "/state";

    mkdirSync(storagePath, { recursive: true });
    const versionFile = join(storagePath, "software-version");
    const softwareVersion = existsSync(versionFile) ? Number.parseInt(readFileSync(versionFile, "utf8"), 10) : 1;

    let node;

    class Requestor extends OtaSoftwareUpdateRequestorServer {
        // The image was fetched and checked by matter.js. Applying it is writing its version
        // down and starting again, once matter.js has stored that an update is under way.
        async applyUpdate(newSoftwareVersion) {
            writeFileSync(versionFile, String(newSoftwareVersion));
            console.log(`interop-dut: applying software version ${newSoftwareVersion}`);
            setTimeout(() => {
                node.close()
                    .then(() => process.exit(APPLIED))
                    .catch(() => process.exit(1));
            }, 500);
        }
    }

    node = await ServerNode.create({
        id: "interop-updatable-light",
        network: { port },
        commissioning: { passcode, discriminator },
        productDescription: {
            name: "Interop updatable light",
            deviceType: OnOffLightDevice.deviceType,
        },
        basicInformation: {
            vendorName: "matter-rs interop harness",
            vendorId: VendorId(vendorId),
            productName: "Interop updatable light",
            productLabel: "Interop updatable light",
            productId,
            nodeLabel: "Interop updatable light",
            serialNumber: "interop-updatable-0001",
            uniqueId: "interop-updatable-light-0001",
            softwareVersion,
            softwareVersionString: `${softwareVersion}.0`,
        },
    });

    const light = new Endpoint(OnOffLightDevice, { id: "light" });
    await node.add(light);

    await node.add(
        new Endpoint(OtaRequestorEndpoint.with(Requestor), {
            id: "ota",
            otaSoftwareUpdateRequestor: {
                // A device may wait up to ten minutes before it asks the provider that
                // announced itself; a test does not.
                announcedUpdateQueryDelay: Seconds(1),
            },
        }),
    );

    for (const signal of ["SIGINT", "SIGTERM"]) {
        process.on(signal, () => {
            console.log(`interop-dut: ${signal} received, going offline`);
            node.close()
                .then(() => process.exit(0))
                .catch(() => process.exit(1));
        });
    }

    await node.start();

    // The harness waits for this line before it lets a controller commission the device, and
    // again after an update.
    console.log(
        `interop-dut: node is online, endpoint ${light.number} serves On/Off, software version ${softwareVersion}`,
    );
}
