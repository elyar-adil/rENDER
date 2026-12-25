# Upstream source and narrowly scoped backport

- Package: `ureq-proto 0.6.4`, from the official crates.io release archive.
- Original archive SHA-256: `f86fd172ccca569e458f61b6bdd6220965a9ef36e672a6852953b51a0e1583be`.
- Original upstream VCS revision: `bd8ec535c6567ab59683446b18fd6c36748afb16`.
- License: MIT OR Apache-2.0 (upstream metadata preserved); accompanying license file(s): LICENSE-APACHE.txt, LICENSE-MIT.txt. The vendored source remains under its upstream license, not the surrounding project's license.
- Upstream fix reference: `ureq-proto 0.7.2`, revision `24dc66a19b86f2ef1b73b4c67aa9df7eb764ec48`, official archive SHA-256 `cab9375d563e483ef4fa1268fbd7c0fefc0e39598920872e1e7eff4f05210b57`.
- Source: https://crates.io/crates/ureq-proto ; https://github.com/algesten/ureq-proto .
- Protocol: https://www.rfc-editor.org/rfc/rfc9112#section-9.3 .

Only the response persistence decision, the close reason, and its tests are backported. The response-only token parser is local so unrelated header handling remains unchanged, even in 0.6.0. HTTP/1.0 without an explicit keep-alive token is not reusable. An explicit close token wins; HTTP/1.1 default persistence remains intact, and existing close-delimited/upgrade rules still apply.

The engine workspace and the independent acceptance harness have different already-locked versions of ureq and ureq-proto. Both retain their original version and all other dependency pins instead of upgrading to the incompatible 0.7.x protocol crate. No request retry is introduced.
