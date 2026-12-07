//! The software renderer repaints only the regions that changed between two frames. That is safe
//! only if the buffer then equals a full redraw of the new frame, which these tests require for
//! the shadowed surfaces the shell draws. They cover the fixes listed in
//! vendor/ICED-SOFTWARE-RENDERER-PATCHES.md.
use iced_core::{Border, Color, Rectangle, Renderer as _, Shadow, Size, Vector, renderer::Quad};
use iced_tiny_skia::{Layer, Renderer, graphics::{Viewport, damage}};

const WIDTH: u32 = 200;
const HEIGHT: u32 = 160;
const GROUND: Color = Color::WHITE;

type Scene = Vec<(Quad, Color)>;

fn window() -> Rectangle { Rectangle::with_size(Size::new(WIDTH as f32, HEIGHT as f32)) }

fn rectangle(x: f32, y: f32, width: f32, height: f32) -> Rectangle { Rectangle { x, y, width, height } }

fn plain(bounds: Rectangle, color: Color) -> (Quad, Color) { (Quad { bounds, ..Quad::default() }, color) }

/// A raised surface like the portal shell's card: rounded, with a soft shadow below it.
fn card(bounds: Rectangle) -> (Quad, Color) {
    let shadow = Shadow { color: Color { a: 0.5, ..Color::BLACK }, offset: Vector::new(0.0, 6.0), blur_radius: 20.0 };
    (Quad { bounds, border: Border::default().rounded(8), shadow, ..Quad::default() }, Color::from_rgb(0.9, 0.9, 0.95))
}

struct Screen { renderer: Renderer, mask: tiny_skia::Mask, pixels: Vec<u8>, shown: Vec<Layer> }

impl Screen {
    /// A buffer showing `scene`, drawn in full.
    fn showing(scene: &Scene) -> Self {
        let mut screen = Self {
            renderer: Renderer::new(iced_core::Font::DEFAULT, 16.into()),
            mask: tiny_skia::Mask::new(WIDTH, HEIGHT).unwrap(),
            pixels: vec![0; (WIDTH * HEIGHT * 4) as usize], shown: Vec::new(),
        };
        screen.record(scene);
        screen.paint(&[window()]);
        screen
    }

    fn record(&mut self, scene: &Scene) {
        self.renderer.reset(window());
        for (quad, color) in scene { self.renderer.fill_quad(*quad, *color); }
        self.shown = self.renderer.layers().to_vec();
    }

    fn paint(&mut self, damage: &[Rectangle]) {
        let mut pixels = tiny_skia::PixmapMut::from_bytes(&mut self.pixels, WIDTH, HEIGHT).unwrap();
        self.renderer.draw(&mut pixels, &mut self.mask, &Viewport::with_physical_size(Size::new(WIDTH, HEIGHT), 1.0), damage, GROUND);
    }

    /// Repaint what differs from the frame on screen, as `window::compositor::present` does.
    fn update(&mut self, scene: &Scene) {
        let previous = std::mem::take(&mut self.shown);
        self.record(scene);
        let changed = damage::diff(&previous, &self.shown, |layer| vec![layer.bounds], Layer::damage);
        assert!(!changed.is_empty(), "the scenes differ");
        self.paint(&damage::group(changed, window()));
    }
}

fn assert_matches_full_redraw(screen: &Screen, scene: &Scene, broken: &str) {
    let full = Screen::showing(scene);
    let wrong = screen.pixels.chunks_exact(4).zip(full.pixels.chunks_exact(4)).filter(|(partial, full)| partial != full).count();
    assert_eq!(wrong, 0, "{broken}: {wrong} pixels differ from a full redraw");
}

#[test]
fn a_change_inside_a_shadowed_card_leaves_the_rest_of_the_frame_alone() {
    let scene = |caret: Color| vec![plain(window(), GROUND), card(rectangle(40.0, 30.0, 120.0, 90.0)), plain(rectangle(60.0, 60.0, 2.0, 16.0), caret)];
    let (on, off) = (scene(Color::BLACK), scene(Color::TRANSPARENT));
    let mut screen = Screen::showing(&on);
    // A blinking caret: every blink repaints a few pixels inside the card.
    for blink in [&off, &on, &off, &on] { screen.update(blink); }
    assert_matches_full_redraw(&screen, &on, "the card's shadow was painted again outside the caret");
}

#[test]
fn a_change_beside_a_shadowed_card_keeps_the_shadow_there() {
    // The marker sits in the shadow's margin, outside the card itself.
    let scene = |marker: Color| vec![plain(window(), GROUND), card(rectangle(40.0, 30.0, 120.0, 90.0)), plain(rectangle(24.0, 60.0, 8.0, 8.0), marker)];
    let (on, off) = (scene(Color::BLACK), scene(Color::TRANSPARENT));
    let mut screen = Screen::showing(&on);
    screen.update(&off);
    assert_matches_full_redraw(&screen, &off, "the shadow under the marker was erased");
}

#[test]
fn moving_a_shadowed_card_clears_its_old_shadow() {
    let scene = |x: f32| vec![plain(window(), GROUND), card(rectangle(x, 30.0, 80.0, 60.0))];
    let mut screen = Screen::showing(&scene(30.0));
    screen.update(&scene(90.0));
    assert_matches_full_redraw(&screen, &scene(90.0), "the old shadow was left behind");
}
