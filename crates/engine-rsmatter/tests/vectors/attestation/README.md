# Device attestation test vectors

What a device holds for its attestation, one file per case: its device attestation certificate
(DAC), the intermediate that issued it (PAI), its certification declaration, the private key of
the DAC, the product id it reports, and whether a commissioner must accept it.

The files are the `test_case_vector.json` files of all 159 commissioner test vectors of the
Matter SDK, taken unchanged from the connectedhomeip repository (Apache-2.0), directory
`credentials/development/commissioner_dut/<case>/`, at revision
`7d9f8b4f6f545453845355e50f747ef0d9fa2531` (with Unix line endings); each file here is named
after its case.

Source: <https://github.com/project-chip/connectedhomeip/tree/7d9f8b4f6f545453845355e50f747ef0d9fa2531/credentials/development/commissioner_dut>.

Every chain ends at one of the two test roots `Chip-Test-PAA-FFF1-Cert.der` and
`Chip-Test-PAA-NoVID-Cert.der` (in `tests/interop/paa` of this repository), the SDK's test trust
store, except `invalid_paa`, whose root is in no trust store. The keys are the published
test keys of the SDK: they attest nothing and protect nothing.

The tests of the attestation check (`src/controller/attestation_tests.rs`) build the
attestation a device with such a vector would send, signed with the vector's key, and check that
every vector gets the verdict of the SDK's commissioner. That verdict is `is_success_case` of the
file, except for five declaration cases a commissioner must accept although a device must not
produce them; the list and its reasons are the SDK's own test of these vectors,
[`TestCommissionerDUTVectors.cpp`](https://github.com/project-chip/connectedhomeip/blob/7d9f8b4f6f545453845355e50f747ef0d9fa2531/src/credentials/tests/TestCommissionerDUTVectors.cpp).
For many cases the tests also name the findings they must have.
