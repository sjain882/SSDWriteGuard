use tray_icon::Icon;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayStatusColor {
    Green,
    Amber,
    Red,
}

/// Generates a crisp 16x16 anti-aliased RGBA circle icon in memory.
pub fn build_status_icon(status: TrayStatusColor) -> Icon {
    const SIZE: u32 = 16;
    let (fill_r, fill_g, fill_b, border_r, border_g, border_b) = match status {
        TrayStatusColor::Green => (34u8, 197u8, 94u8, 21u8, 128u8, 61u8),
        TrayStatusColor::Amber => (245u8, 158u8, 11u8, 180u8, 83u8, 9u8),
        TrayStatusColor::Red => (239u8, 68u8, 68u8, 153u8, 27u8, 27u8),
    };

    let mut rgba = vec![0u8; (SIZE * SIZE * 4) as usize];
    let center = (SIZE as f32 - 1.0) / 2.0;
    let outer_radius = 6.8_f32;
    let border_inner = 5.4_f32;

    for y in 0..SIZE {
        for x in 0..SIZE {
            let dx = x as f32 - center;
            let dy = y as f32 - center;
            let dist = (dx * dx + dy * dy).sqrt();

            let idx = ((y * SIZE + x) * 4) as usize;

            if dist <= outer_radius + 0.6 {
                // Smooth alpha at the outer edge
                let alpha = if dist <= outer_radius - 0.5 {
                    1.0_f32
                } else {
                    ((outer_radius + 0.6 - dist) / 1.1).clamp(0.0, 1.0)
                };

                // Blend between fill color and darker rim for crisp visibility on light/dark taskbars
                let border_t = ((dist - border_inner) / (outer_radius - border_inner)).clamp(0.0, 1.0);
                let mut r = fill_r as f32 * (1.0 - border_t) + border_r as f32 * border_t;
                let mut g = fill_g as f32 * (1.0 - border_t) + border_g as f32 * border_t;
                let mut b = fill_b as f32 * (1.0 - border_t) + border_b as f32 * border_t;

                // Subtle top-left specular highlight
                let hl_dx = x as f32 - (center - 2.0);
                let hl_dy = y as f32 - (center - 2.0);
                let hl_dist = (hl_dx * hl_dx + hl_dy * hl_dy).sqrt();
                if dist < border_inner && hl_dist < 3.2 {
                    let boost = (1.0 - hl_dist / 3.2) * 0.25;
                    r += (255.0 - r) * boost;
                    g += (255.0 - g) * boost;
                    b += (255.0 - b) * boost;
                }

                rgba[idx] = r.round().clamp(0.0, 255.0) as u8;
                rgba[idx + 1] = g.round().clamp(0.0, 255.0) as u8;
                rgba[idx + 2] = b.round().clamp(0.0, 255.0) as u8;
                rgba[idx + 3] = (alpha * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        }
    }

    Icon::from_rgba(rgba, SIZE, SIZE).expect("valid 16x16 RGBA tray icon")
}
