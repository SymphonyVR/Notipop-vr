# Vendored NexaEngine Embedded Crates (Temporary)

This directory contains a minimal, verbatim snapshot of the **NexaEngine Embedded** crates required to build `vr-notifications` standalone without a sibling `../NexaEngine` checkout. It will be replaced by the public NexaEngine revision once NexaEngine is released.

## Included crates & assets

- `crates/nexa-render-core` — backend-neutral semantic render ABI (`MIT OR Apache-2.0`)
- `crates/nexa-render-cpu` — CPU (`softbuffer`) rasterization backend with `PreparedText` scratch-buffer reuse (`MIT OR Apache-2.0`)
- `crates/nexa-font` — canonical `cosmic-text` `FontSystem` global (`MIT OR Apache-2.0`)
- `assets/fonts/NotoSansJP-VariableFont_wght.ttf` — embedded fallback font (`SIL Open Font License 1.1`, see `assets/fonts/OFL-NotoSansJP.txt`; ship `OFL-NotoSansJP.txt` alongside release binaries)

## Licenses

- `LICENSE-MIT` and `LICENSE-APACHE` (verbatim from upstream `NexaEngine`)
- `assets/fonts/OFL-NotoSansJP.txt` (`SIL Open Font License 1.1`)

## Pinned origin

- Base commit: `9a530be018b759542cc631043d14a94bc4e0836a` (`gpu-teacher`)
- Directory layout mirrors upstream so `nexa-font/src/lib.rs`'s `include_bytes!("../../../assets/fonts/NotoSansJP-VariableFont_wght.ttf")` and relative crate paths remain unmodified.
