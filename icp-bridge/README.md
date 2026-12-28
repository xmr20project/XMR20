# The XMR20 bridge programs on ICP

Two programs (canisters) on the Internet Computer.

- `canister`: the bridge program, `kbdwf-syaaa-aaaas-qhiuq-cai`. It reads Solana through several providers and Monero through several nodes, and gives the second of the two signatures that every crossing needs. The first comes from the XMR20 server.
- `guard`: makes changes to the bridge program public 24 hours before they count. New code and settings are announced with a reason, a link, the exact values and the SHA-256 of the code, and wait. The bridge can be paused at once; a pause ends by itself after 72 hours at most. The guard only binds once it is the bridge program's only controller. Who controls it now can be read on ICP (below).

The rules of the token ledger are in `core`, the same ones the wallets and the index run.

Experimental software, without an outside audit.

## Check that this is what runs

Needs Rust 1.99.0 with the target `wasm32-unknown-unknown`.

    ./build.sh bridge
    ./build.sh guard

Each prints a SHA-256, the same in whatever folder this lies:

    bridge  c618e692129ec4add7f3ec68fad522e134d01e626bfded8fe701ed9a7f56249a
    guard   ae224b5c2d7d98278854ffa3abcd43cc70035ad1f7c00d64d6a148613dd0fba3

The bridge program installed on 26 December 2026 shows `328f110c14aa2fda...` instead. It has the same source, but it was built before this folder was one workspace, when the place of the files still changed the result. It becomes checkable with the next update.

What runs, and who controls it, anybody can read from ICP:

    icp canister status kbdwf-syaaa-aaaas-qhiuq-cai -n ic -p --identity anonymous

The builds were compared on macOS (Apple silicon). Another system may give another SHA-256.

`vendor` holds two packages by others, slightly changed, with their own licences.
