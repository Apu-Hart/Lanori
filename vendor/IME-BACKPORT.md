# Windows IME on Iced 0.13

The desktop client uses Iced 0.13.1. The patches keep the locked versions of
iced_core 0.13.2, iced_runtime 0.13.2, iced_widget 0.13.4, iced_winit 0.13.0,
and iced_wgpu 0.13.5. The renderer and winit dependency versions are unchanged.

The typed IME events and Shell-to-window request follow Iced
[PR #2777](https://github.com/iced-rs/iced/pull/2777), merged as
`5ab056318e7c2db981f008bd65d9e0b2aacb46c5`. The candidate rectangle and
scroll translation follow [PR #2918](https://github.com/iced-rs/iced/pull/2918),
merged as `b89c412496d75885d1967369150addf44d5a02e2`. Preedit uses the existing
TextInput paragraph at its normal font and size rather than installing a new overlay.
The app keeps its 0.13 widget and redraw APIs, and requests IME only for a focused
editable field in the real Windows application window.

The newly vendored crates are based on the crates.io archives and the commit
IDs recorded in their `.cargo_vcs_info.json` files:

- iced_core 0.13.2: `7ea4da55b7715fd100af73caab6d239691d37977`
- iced_runtime 0.13.2: `b1c13e285ee6009a3c547ffb12038b0ca91c4d35`

Each patched Iced crate carries its upstream MIT license. The feature is
Windows-only at the event conversion and native window boundary.

The local `iced_widget` patch also animates only the text field border. The
desktop styles leave the field background transparent and retain the existing
selection and composition colors. The focus transition uses the widget's own
redraw scheduling.
