# Apple Blocks runtime declaration

Metal 0.31 and wgpu-hal 24 depend on block 0.1.6. The crates.io archive
(SHA-256 `0d8c1fef690941d3e7788d328517591fecc684c084084702d6ff1641e993699a`)
declares `_NSConcreteStackBlock` with an empty enum. Rust reports an
[uninhabited static](https://github.com/rust-lang/rust/issues/74840) that
will become a hard error.

The local copy uses the declaration in the Apple SDK's `Block.h`
(`void * _NSConcreteStackBlock[32]`) and takes the symbol's address without
creating a Rust reference. The block still stores a single pointer. The
existing C ABI and Rust 2015 edition are explicit.

The import keeps the library, README and manifest, omits the Objective-C
test fixture and its dev dependency, and includes the MIT notice for the
author named in the manifest. Run `cargo test --locked -p block` on macOS
to exercise copying, retaining and invoking a captured closure.

When neither dependency needs this patch, remove it from Cargo, the macOS
test step and the upstream advisory scan. The scan includes the registry
version because cargo-audit skips local paths.
