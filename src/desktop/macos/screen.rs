//! Quartz places screens in points. The model, frame and HUD use backing pixels.
use super::objc::{Id, Pool, class, msg};
use super::*;
use core_graphics::{
    base::{kCGBitmapByteOrder32Big, kCGImageAlphaPremultipliedLast},
    color_space::CGColorSpace,
    context::CGContext,
    display::{CFArray, CGDisplay, CGSize},
    window,
};
use std::ffi::{CStr, c_char, c_void};

#[derive(Clone, Copy)]
pub(crate) struct Screen {
    pub(crate) points: CGRect,
    pub(crate) pixels: Rect,
    pub(crate) scale: f64,
    id: u32,
    primary: bool,
}

impl Screen {
    pub(crate) fn info(&self) -> MonitorInfo {
        MonitorInfo {
            id: self.id.to_string(),
            bounds: self.pixels,
            primary: self.primary,
            scale_factor: self.scale,
        }
    }

    pub(crate) fn to_point(self, x: i32, y: i32) -> CGPoint {
        CGPoint::new(
            self.points.origin.x + f64::from(x - self.pixels.x) / self.scale,
            self.points.origin.y + f64::from(y - self.pixels.y) / self.scale,
        )
    }

    pub(super) fn to_pixels(self, p: CGPoint) -> (i32, i32) {
        (
            self.pixels.x + ((p.x - self.points.origin.x) * self.scale).floor() as i32,
            self.pixels.y + ((p.y - self.points.origin.y) * self.scale).floor() as i32,
        )
    }
}

// Preserve adjacent display edges. Multiplying a global origin by the local
// scale would overlap a 1x screen immediately to the right of a Retina screen.
fn layout(screens: &mut [Screen], horizontal: bool) {
    let axis = |s: &Screen| {
        let r = s.points;
        if horizontal {
            (r.origin.x, r.size.width)
        } else {
            (r.origin.y, r.size.height)
        }
    };
    screens.sort_by(|a, b| axis(a).0.total_cmp(&axis(b).0));
    let mut offsets = Vec::new();
    let mut origin = 0;
    for s in &mut *screens {
        let (start, size) = axis(s);
        let shift = offsets
            .iter()
            .filter_map(|&(end, offset)| (end <= start).then_some(offset))
            .fold(0., f64::max);
        let pixel = (start + shift).round() as i32;
        if s.primary {
            origin = pixel;
        }
        if horizontal {
            s.pixels.x = pixel;
        } else {
            s.pixels.y = pixel;
        }
        offsets.push((start + size, shift + size * (s.scale - 1.)));
    }
    for s in screens {
        if horizontal {
            s.pixels.x -= origin;
        } else {
            s.pixels.y -= origin;
        }
    }
}

pub(crate) fn screens() -> Result<Vec<Screen>, DesktopError> {
    let mut screens = Vec::new();
    for id in CGDisplay::active_displays()
        .map_err(|e| DesktopError::Unavailable(format!("CGGetActiveDisplayList ({e})")))?
    {
        let d = CGDisplay::new(id);
        if d.mirrors_display() != 0 {
            continue;
        }
        let points = d.bounds();
        let mode = d
            .display_mode()
            .ok_or_else(|| DesktopError::Unavailable(format!("CGDisplayCopyDisplayMode ({id})")))?;
        let scale = mode.pixel_width() as f64 / mode.width() as f64;
        screens.push(Screen {
            id,
            primary: d.is_main(),
            points,
            scale,
            pixels: Rect {
                x: 0,
                y: 0,
                width: (points.size.width * scale).round() as u32,
                height: (points.size.height * scale).round() as u32,
            },
        });
    }
    if screens.is_empty() {
        return Err(DesktopError::Unavailable(
            "CGGetActiveDisplayList (empty)".into(),
        ));
    }
    layout(&mut screens, true);
    layout(&mut screens, false);
    screens.sort_by_key(|s| (!s.primary, s.id));
    Ok(screens)
}

pub(crate) fn capture_capabilities() -> (bool, bool) {
    if !ScreenCaptureAccess.preflight() {
        return (false, false);
    }
    let sample = CGRect::new(&CGPoint::default(), &CGSize::new(1., 1.));
    let direct = CGDisplay::main().image_for_rect(sample).is_some();
    let filtered = window::create_window_list(window::kCGWindowListOptionOnScreenOnly, 0)
        .and_then(|ids| {
            window::create_image_from_array(
                sample,
                ids.into_untyped(),
                window::kCGWindowImageBestResolution,
            )
        })
        .is_some();
    (direct, filtered)
}

pub(super) fn capture(screens: &[Screen], bounds: Rect) -> Result<RgbaImage, DesktopError> {
    if !ScreenCaptureAccess.preflight() {
        return Err(DesktopError::Unavailable(
            "CGPreflightScreenCaptureAccess".into(),
        ));
    }
    let mut frame = RgbaImage::new(bounds.width, bounds.height);
    // The context borrows the frame allocation, and is dropped before the frame is returned.
    let context = CGContext::create_bitmap_context(
        Some(frame.as_mut_ptr().cast()),
        bounds.width as usize,
        bounds.height as usize,
        8,
        bounds.width as usize * 4,
        &CGColorSpace::create_device_rgb(),
        kCGBitmapByteOrder32Big | kCGImageAlphaPremultipliedLast,
    );
    let hud = *HUD.lock().unwrap();
    let windows = if let Some(hud) = hud {
        // Window IDs are stored as pointer-sized values, not CFNumbers.
        let mut ids = window::create_window_list(window::kCGWindowListOptionOnScreenOnly, 0)
            .ok_or_else(|| DesktopError::Backend("CGWindowListCreate".into()))?
            .get_all_values();
        ids.retain(|id| !hud.ids.contains(&(*id as usize as u32)));
        Some(CFArray::from_copyable(&ids))
    } else {
        None
    };
    for s in screens {
        let b = s.pixels;
        if !bounds.contains(b.x, b.y) {
            continue;
        }
        let image = if let Some(windows) = &windows {
            window::create_image_from_array(
                s.points,
                windows.to_untyped(),
                window::kCGWindowImageBestResolution,
            )
        } else {
            CGDisplay::new(s.id).image()
        }
        .ok_or_else(|| DesktopError::Backend(format!("Quartz display capture ({})", s.id)))?;
        let offset = CGPoint::new(
            f64::from(b.x - bounds.x),
            f64::from(bounds.height) - f64::from(b.y - bounds.y) - f64::from(b.height),
        );
        context.draw_image(
            CGRect::new(&offset, &CGSize::new(b.width.into(), b.height.into())),
            &image,
        );
    }
    drop(context);
    Ok(frame)
}

type Ref = *const c_void;
unsafe extern "C" {
    fn CFDictionaryGetValue(dict: Ref, key: Ref) -> Id;
    fn CGRectMakeWithDictionaryRepresentation(value: Ref, rect: *mut CGRect) -> bool;
}

pub(super) fn active_window(screens: &[Screen]) -> Option<WindowInfo> {
    let _pool = Pool::new();
    let pid = unsafe {
        let workspace = msg!(class(c"NSWorkspace"), c"sharedWorkspace", Id);
        let front = msg!(workspace, c"frontmostApplication", Id);
        msg!(front, c"processIdentifier", i32)
    };
    if pid <= 0 {
        return None;
    }
    let list = window::copy_window_info(
        window::kCGWindowListOptionOnScreenOnly | window::kCGWindowListExcludeDesktopElements,
        0,
    )?;
    // Quartz returns front-to-back dictionaries. CFNumber and CFString are
    // toll-free bridged to NSNumber and NSString and borrowed from the list.
    for dict in &list {
        unsafe {
            let value = |key| CFDictionaryGetValue(*dict, key);
            if msg!(value(window::kCGWindowOwnerPID.cast()), c"intValue", i32) != pid
                || msg!(value(window::kCGWindowLayer.cast()), c"intValue", i32) != 0
            {
                continue;
            }
            let string = |key| {
                let text = msg!(value(key), c"UTF8String", *const c_char);
                (!text.is_null()).then(|| CStr::from_ptr(text).to_string_lossy().into_owned())
            };
            let id = msg!(
                value(window::kCGWindowNumber.cast()),
                c"unsignedIntValue",
                u32
            );
            let value = value(window::kCGWindowBounds.cast());
            let mut rect = CGRect::default();
            let bounds =
                if !value.is_null() && CGRectMakeWithDictionaryRepresentation(value, &mut rect) {
                    screens
                        .iter()
                        .find(|s| s.points.is_intersects(&rect))
                        .map(|s| {
                            let (x, y) = s.to_pixels(rect.origin);
                            Rect {
                                x,
                                y,
                                width: (rect.size.width * s.scale).round() as u32,
                                height: (rect.size.height * s.scale).round() as u32,
                            }
                        })
                } else {
                    None
                };
            return Some(WindowInfo {
                id: id.to_string(),
                title: string(window::kCGWindowName.cast()).unwrap_or_default(),
                app: string(window::kCGWindowOwnerName.cast()),
                bounds,
            });
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backing_pixel_edges_survive_mixed_scales_and_negative_origins() {
        let display = |x: f64, y: f64, scale: f64| Screen {
            id: 0,
            primary: x == 0. && y == 0.,
            scale,
            points: CGRect::new(&CGPoint::new(x, y), &CGSize::new(1440., 900.)),
            pixels: Rect {
                x: 0,
                y: 0,
                width: (1440. * scale) as u32,
                height: (900. * scale) as u32,
            },
        };
        let mut screens = [
            display(-1440., 0., 2.),
            display(0., 0., 2.),
            display(1440., 0., 1.),
            display(0., -900., 1.),
        ];
        layout(&mut screens, true);
        layout(&mut screens, false);
        for screen in screens {
            let b = screen.pixels;
            let origin = screen.points.origin;
            assert_eq!(b.x, (origin.x * 2.) as i32);
            assert_eq!(b.y, origin.y as i32);
            let last = (b.x + b.width as i32 - 1, b.y + b.height as i32 - 1);
            assert_eq!(screen.to_pixels(screen.to_point(last.0, last.1)), last);
        }
    }
}
