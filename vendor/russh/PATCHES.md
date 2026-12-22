# russh 0.66.1

The source is from [crates.io](https://crates.io/crates/russh/0.66.1) under the [Apache License 2.0](LICENSE).
The original crate SHA-256 is `05a1adeb032888903134d04e957178e8a961aa1978d9d964133712097e339563`.

This build carries the channel cleanup change from [PR #887](https://github.com/Eugeny/russh/pull/887)
for [russh #865](https://github.com/Eugeny/russh/issues/865).
Both roles reserve the channel number until the peer's CLOSE arrives. A locally closed
channel releases its buffers and any handle with a dropped reader. A live reader receives
the peer's Close message and the handler receives one callback. Output queued behind
a closed window remains with the SSH protocol engine until it can be sent.
Separately, a cancelled opener that has dropped its receiver cannot take ownership of a late confirmation.
The server initiates closure of that channel immediately. EOF still allows a reverse reply.

The private manifest omits examples, benches and unrelated development dependencies.
Upstream test fixtures with sample keys and tests that need extra tools have been omitted.
This copy also omits the optional 3DES implementation. The remaining AES test fixtures
generate keys and IVs for each run. Debug logs no longer print signing keys, agent
identities, signing payloads or response buffers.
The server SDK packages this same source as a private module with the gateway feature set.
When replacing this copy, check local close, peer close, delayed window updates, half-close
and cancelled opens in both gateway modes and the packaged SDK.
