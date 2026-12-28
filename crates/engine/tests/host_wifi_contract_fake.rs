//! Runs the contract suite of a backend that sets up the Wi-Fi of its host against the fake
//! host. A case that fails here is a defect of the fake or of the suite, never of a backend.

use matter_rs_engine::contract::host_wifi::{HostUnderTest, SimulatedHost};
use matter_rs_engine::host_wifi_contract_tests;
use matter_rs_engine::testing::FakeHost;

struct Fake;

impl HostUnderTest for Fake {
    fn host(&self) -> Box<dyn SimulatedHost> {
        Box::new(FakeHost::new())
    }
}

host_wifi_contract_tests!(Fake);
