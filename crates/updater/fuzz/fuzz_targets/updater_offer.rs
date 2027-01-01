//! Feeds arbitrary bytes to the update helper as the offer of the service, on a machine
//! made for this target. The helper may not panic, and the package manager may be asked to
//! install only when the offer is the one image this target signed itself.

#![no_main]

use std::io::{self, Cursor, Read, Write};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use libfuzzer_sys::fuzz_target;
use matter_rs_update_image::sign::{SecretKey, describe, seal};
use matter_rs_update_image::{Architecture, Trust, TrustedKey};
use matter_rs_updater::{
    Alive, Helper, Ineligible, InstallOutcome, Installation, Outcome, PackageFields, PackageSink,
    PackageState, Phase, Refusal, Service, System, Timing, Which, run,
};

/// A key for this target only: its digits are public.
const FUZZ_KEY: &str = "00000000000000000000000000000000000000000000000000000000000000f6";

const PACKAGE: &[u8] = b"the one package the fuzz target signs";

static KEY: LazyLock<[TrustedKey; 1]> =
    LazyLock::new(|| [SecretKey::from_hex(FUZZ_KEY).expect("a key").public()]);

/// The one image that may be installed.
static IMAGE: LazyLock<Vec<u8>> = LazyLock::new(|| {
    let key = SecretKey::from_hex(FUZZ_KEY).expect("a key");
    let manifest = describe(PACKAGE, "1.2.4", 1_002_005, Architecture::Amd64, 1, "2027");
    let mut payload = seal(&manifest, &[&key]).expect("an envelope");
    payload.extend_from_slice(PACKAGE);
    let total = 16 + payload.len();
    let mut file = Vec::with_capacity(total);
    file.extend_from_slice(&0x1BEE_F11E_u32.to_le_bytes());
    file.extend_from_slice(&(total as u64).to_le_bytes());
    file.extend_from_slice(&0_u32.to_le_bytes());
    file.extend_from_slice(&payload);
    file
});

/// A machine on which everything works, so that only the offer decides.
struct Machine {
    offer: Vec<u8>,
    package: Arc<Mutex<Option<Vec<u8>>>>,
    version: &'static str,
    journal: Option<Vec<u8>>,
    nonce: Option<String>,
    clock: Duration,
    installs: u32,
}

struct Sink(Vec<u8>, Arc<Mutex<Option<Vec<u8>>>>);

impl Write for Sink {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl PackageSink for Sink {
    fn keep(self: Box<Self>) -> io::Result<()> {
        *self.1.lock().expect("no panic before") = Some(self.0);
        Ok(())
    }
}

impl System for Machine {
    fn installation(&mut self) -> Result<Installation, Ineligible> {
        Ok(Installation {
            version: self.version.to_owned(),
            arch: Architecture::Amd64,
        })
    }

    fn package_state(&mut self) -> PackageState {
        PackageState::Installed(self.version.to_owned())
    }

    fn stage_offer(&mut self) -> Result<Option<u64>, Refusal> {
        Ok(Some(self.offer.len() as u64))
    }

    fn remove_offer(&mut self) -> bool {
        true
    }

    fn offer_lies(&mut self) -> bool {
        false
    }

    fn staged(&mut self) -> io::Result<(Box<dyn Read>, u64)> {
        Ok((Box::new(Cursor::new(self.offer.clone())), self.offer.len() as u64))
    }

    fn package_sink(&mut self) -> io::Result<Box<dyn PackageSink>> {
        Ok(Box::new(Sink(Vec::new(), Arc::clone(&self.package))))
    }

    fn package_fields(&mut self) -> Result<PackageFields, String> {
        Ok(PackageFields {
            package: "matter-rs".to_owned(),
            version: "1.2.4".to_owned(),
            architecture: "amd64".to_owned(),
        })
    }

    fn is_newer(&mut self, _candidate: &str, _installed: &str) -> bool {
        true
    }

    fn free_space(&mut self) -> io::Result<u64> {
        Ok(u64::MAX)
    }

    fn build_way_back(&mut self) -> Result<(), String> {
        Ok(())
    }

    fn preflight(&mut self) -> Result<(), String> {
        Ok(())
    }

    fn install(&mut self, which: Which) -> InstallOutcome {
        assert_eq!(which, Which::Update);
        self.installs += 1;
        let package = self.package.lock().expect("no panic before").clone();
        assert_eq!(
            package.as_deref(),
            Some(PACKAGE),
            "a package reached the package manager that the target did not sign"
        );
        self.version = "1.2.4";
        InstallOutcome::Done
    }

    fn configure(&mut self) {}

    fn new_helper_works(&mut self) -> bool {
        true
    }

    fn service(&mut self) -> Service {
        Service {
            active: true,
            main_pid: 7,
        }
    }

    fn start_service(&mut self) {}

    fn alive(&mut self) -> Option<Alive> {
        (self.version == "1.2.4").then(|| Alive {
            nonce: self.nonce.clone().unwrap_or_default(),
            version: "1.2.4".to_owned(),
        })
    }

    fn clear_alive(&mut self) {}

    fn read_journal(&mut self) -> io::Result<Option<Vec<u8>>> {
        Ok(self.journal.clone())
    }

    fn write_journal(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.nonce = matter_rs_updater::Journal::parse(bytes).map(|journal| journal.nonce);
        self.journal = Some(bytes.to_vec());
        Ok(())
    }

    fn remove_journal(&mut self) {
        self.journal = None;
    }

    fn read_failed(&mut self) -> Vec<u8> {
        Vec::new()
    }

    fn write_failed(&mut self, _bytes: &[u8]) {}

    fn write_status(&mut self, _json: &str) {}

    fn clear_work(&mut self) {}

    fn nonce(&mut self) -> io::Result<[u8; 16]> {
        Ok([9; 16])
    }

    fn now(&mut self) -> Duration {
        self.clock
    }

    fn wall(&mut self) -> u64 {
        0
    }

    fn sleep(&mut self, duration: Duration) {
        self.clock += duration;
    }

    fn checkpoint(&mut self, _phase: Phase) {}

    fn log(&mut self, _line: &str) {}
}

fn offer(bytes: &[u8]) {
    let mut machine = Machine {
        offer: bytes.to_vec(),
        package: Arc::new(Mutex::new(None)),
        version: "1.2.3",
        journal: None,
        nonce: None,
        clock: Duration::ZERO,
        installs: 0,
    };
    let helper = Helper {
        version: "0.0.0",
        test_build: false,
        enabled: true,
        offers: "/var/lib/matter-rs/self-update",
        trust: Trust::new(&*KEY, &[]),
        timing: Timing::default(),
    };
    let outcome = run(&mut machine, &helper);
    let genuine = bytes == IMAGE.as_slice();
    match outcome {
        Outcome::Installed { .. } => {
            assert!(genuine, "an offer was installed that the target did not sign");
            assert_eq!(machine.installs, 1);
        }
        Outcome::Refused(_) => {
            assert!(!genuine, "the signed image was refused");
            assert_eq!(machine.installs, 0);
        }
        other => panic!("{other:?}"),
    }
    assert!(machine.journal.is_none());
}

fuzz_target!(|data: &[u8]| {
    // As it comes, and laid over the signed image, so that the fuzzer starts from an offer
    // that is right in all but the bytes it chooses.
    offer(data);
    let mut laid_over = IMAGE.clone();
    for (target, byte) in laid_over.iter_mut().zip(data) {
        *target ^= byte;
    }
    offer(&laid_over);
});
