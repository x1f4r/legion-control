//! Colours of a Windows title bar, so that it continues the page below it.

/// Paints the title bar of the top-level window `hwnd` with `ground` and its title and buttons with
/// `ink`, each red, green, blue. Windows 11 can; Windows 10 refuses and keeps its own light or dark
/// bar, which needs no answer.
#[cfg(all(windows, feature = "desktop-shell"))]
#[allow(unsafe_code)]
pub fn set_caption_colors(hwnd: isize, ground: (u8, u8, u8), ink: (u8, u8, u8)) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Dwm::{
        DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR, DwmSetWindowAttribute,
    };

    for (attribute, color) in [(DWMWA_CAPTION_COLOR, ground), (DWMWA_TEXT_COLOR, ink)] {
        let value = color_ref(color);
        // SAFETY: `value` is a live `COLORREF`, which both attributes take, and its exact size is
        // passed. A handle that is no longer a window makes the call fail without touching memory.
        let _ = unsafe {
            DwmSetWindowAttribute(
                HWND(hwnd as *mut _),
                attribute,
                std::ptr::from_ref(&value).cast(),
                size_of::<u32>() as u32,
            )
        };
    }
}

/// A colour as Windows packs it: `0x00bbggrr`.
#[cfg(any(all(windows, feature = "desktop-shell"), test))]
const fn color_ref((r, g, b): (u8, u8, u8)) -> u32 {
    r as u32 | (g as u32) << 8 | (b as u32) << 16
}

#[cfg(test)]
mod tests {
    #[test]
    fn windows_takes_colours_blue_first() {
        assert_eq!(super::color_ref((0x17, 0x18, 0x1b)), 0x001b_1817);
    }
}
