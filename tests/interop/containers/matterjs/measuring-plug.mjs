// A matter.js plug that measures: one endpoint that is an On/Off Plug-in Unit and an
// Electrical Sensor at once, as plugs with a meter are built. It serves the power measurement
// (alternating current: voltage, current, active power), the energy measurement (imported and
// exported, cumulative and periodic) and the power topology of a sensor that measures a set of
// endpoints, which holds its own endpoint and nothing else: the layout of plugs as they are
// sold.
//
// The readings are chosen for what a bridge can get wrong on the way: the power and the energy
// do not fit 32 bits, the current is null (not measured at the moment), and the accuracies are
// structures with a list of structures in them. Every --interval seconds (2 by default) the
// power grows by one milliwatt and the imported energy by one watt hour, with the event of the
// energy measurement; the voltage never changes, nothing is exported, and the periodic
// energies are null.
//
// Usage (inside the container built from the Dockerfile next to this file):
//   node measuring-plug.mjs --passcode=20202021 --discriminator=1911 --port=5582 --storage-path=/state

import { Endpoint, Environment, ServerNode, VendorId } from "@matter/main";
import { ElectricalEnergyMeasurementServer } from "@matter/main/behaviors/electrical-energy-measurement";
import { ElectricalPowerMeasurementServer } from "@matter/main/behaviors/electrical-power-measurement";
import { PowerTopologyServer } from "@matter/main/behaviors/power-topology";
import { OnOffPlugInUnitDevice } from "@matter/main/devices/on-off-plug-in-unit";

const vars = Environment.default.vars;

const passcode = vars.number("passcode") ?? 20202021;
const discriminator = vars.number("discriminator") ?? 1911;
const port = vars.number("port") ?? 5582;
const vendorId = vars.number("vendorid") ?? 0xfff1;
const productId = vars.number("productid") ?? 0x8003;
const interval = vars.number("interval") ?? 2;

// The kinds of measurement, by their numbers in the specification.
const VOLTAGE = 1;
const ACTIVE_CURRENT = 2;
const ACTIVE_POWER = 5;
const ELECTRICAL_ENERGY = 14;

// Above 32 bits, below what a JavaScript number holds exactly.
const FIRST_POWER_MW = 4_300_000_123;
const FIRST_ENERGY_MWH = 9_000_000_000_123;
const VOLTAGE_MV = 230_100;
const LARGEST = 2 ** 52;
// The endpoint of the plug, which is also the one endpoint its power topology lists.
const PLUG_ENDPOINT = 1;

function accuracyOf(measurementType) {
    return {
        measurementType,
        measured: true,
        minMeasuredValue: -LARGEST,
        maxMeasuredValue: LARGEST,
        accuracyRanges: [{ rangeMin: -LARGEST, rangeMax: LARGEST, percentMax: 100 }],
    };
}

const node = await ServerNode.create({
    id: "interop-measuring-plug",
    network: { port },
    commissioning: { passcode, discriminator },
    productDescription: {
        name: "Interop measuring plug",
        deviceType: OnOffPlugInUnitDevice.deviceType,
    },
    basicInformation: {
        vendorName: "matter-rs interop harness",
        vendorId: VendorId(vendorId),
        productName: "Interop measuring plug",
        productLabel: "Interop measuring plug",
        productId,
        nodeLabel: "Interop plug",
        serialNumber: "interop-plug-0001",
        uniqueId: "interop-measuring-plug-0001",
    },
});

const MeasuringPlug = OnOffPlugInUnitDevice.with(
    PowerTopologyServer.with("SetTopology"),
    ElectricalPowerMeasurementServer.with("AlternatingCurrent"),
    ElectricalEnergyMeasurementServer.with("ImportedEnergy", "ExportedEnergy", "CumulativeEnergy", "PeriodicEnergy"),
);

const plug = new Endpoint(MeasuringPlug, {
    id: "plug",
    number: PLUG_ENDPOINT,
    powerTopology: { availableEndpoints: [PLUG_ENDPOINT] },
    electricalPowerMeasurement: {
        powerMode: 2,
        numberOfMeasurementTypes: 3,
        accuracy: [accuracyOf(VOLTAGE), accuracyOf(ACTIVE_CURRENT), accuracyOf(ACTIVE_POWER)],
        voltage: VOLTAGE_MV,
        activeCurrent: null,
        activePower: FIRST_POWER_MW,
    },
    electricalEnergyMeasurement: {
        accuracy: accuracyOf(ELECTRICAL_ENERGY),
        cumulativeEnergyImported: { energy: FIRST_ENERGY_MWH },
        cumulativeEnergyExported: { energy: 0 },
        periodicEnergyImported: null,
        periodicEnergyExported: null,
    },
});
await node.add(plug);

let ticks = 0;
const timer = setInterval(() => {
    ticks += 1;
    plug.act(async agent => {
        agent.electricalPowerMeasurement.state.activePower = FIRST_POWER_MW + ticks;
        // Sets the attribute and sends the event of the measurement.
        agent.electricalEnergyMeasurement.setMeasurement({
            cumulativeEnergy: { imported: { energy: FIRST_ENERGY_MWH + ticks * 1000 } },
        });
    }).catch(error => console.log(`interop-dut: a reading was not set: ${error}`));
}, interval * 1000);

for (const signal of ["SIGINT", "SIGTERM"]) {
    process.on(signal, () => {
        console.log(`interop-dut: ${signal} received, going offline`);
        clearInterval(timer);
        node.close()
            .then(() => process.exit(0))
            .catch(() => process.exit(1));
    });
}

await node.start();

// The harness waits for this line before it lets a controller commission the device.
console.log(`interop-dut: node is online, endpoint ${plug.number} serves the plug and its readings`);
