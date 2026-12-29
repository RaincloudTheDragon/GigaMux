//! Shared 32×32 play-triangle mark for the window, taskbar, and tray (same pixels as `packaging/windows/gigamux.ico`).

/// RGBA bytes, width, and height for the generated GigaMux mark.
pub fn rgba() -> (Vec<u8>, u32, u32) {
    const N: u32 = 32;
    let mut rgba = Vec::with_capacity((N * N * 4) as usize);
    for y in 0..N {
        for x in 0..N {
            let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
            // Rounded-square coverage.
            let dx = (fx - 16.0).abs() - 10.0;
            let dy = (fy - 16.0).abs() - 10.0;
            let d = dx.max(0.0).hypot(dy.max(0.0)) - 5.5;
            let a = (0.5 - d).clamp(0.0, 1.0);
            // Right-pointing triangle.
            let tri = fx >= 11.0 && (fy - 16.0).abs() <= (23.0 - fx) * 0.6;
            let [r, g, b] = if tri { [255, 255, 255] } else { [52, 120, 220] };
            rgba.extend([r, g, b, (a * 255.0) as u8]);
        }
    }
    (rgba, N, N)
}
