# Iced software renderer fixes

Mercury draws with Iced's software renderer when a GPU renderer is unavailable
or not selected. In a window that renderer repaints only the regions that changed
since the last frame. The published crate got shadows wrong on that path, so a
surface with a shadow, such as the shell's card, grew darker with every blink of
the composer's caret until the window was unreadable.

| Crate | Published source | Mercury patch |
| --- | --- | --- |
| iced_tiny_skia 0.14.1 | [crates.io](https://crates.io/crates/iced_tiny_skia/0.14.1), from [Iced](https://github.com/iced-rs/iced) under its MIT license | Paint a quad's shadow through the clip mask and compute only the part inside it. Draw the shadow when the clip covers it but not the quad. Include the shadow in the region a changed quad repaints. |

The changes are marked `Mercury:` in `src/engine.rs` and `src/layer.rs`. The
[partial redraw tests](../crates/desktop/src/partial_redraw_tests.rs) require a
partial repaint to equal a full one.

Iced's development branch replaces this renderer, so 0.14 will not receive these
fixes. Remove the override when Mercury moves to an Iced release with a
different software renderer.
