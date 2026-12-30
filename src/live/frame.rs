//! Monitor mirroring: turns the draw calls of one `onDraw` into a compact text the bridge script
//! can replay with the game's own `screen` functions.
//!
//! Format: commands separated by `|`, each one letter followed by comma separated arguments.
//! Text arguments start with `'` and have `%`, `,`, `|` and everything outside printable ASCII
//! written as `%XX` bytes. The letters are listed in `examples/live_bridge.lua`.

use std::fmt::Write;

use crate::screen::{DrawCall, MapColors, Rgba, Shape};

/// Frames longer than this are cut off after the last command that fits. The game's limit for
/// HTTP replies is not documented, so this only keeps runaway scripts in check.
pub const MAX_FRAME_BYTES: usize = 65536;

/// Letters for `setMapColorOcean` to `setMapColorGravel`, in the order of [`MapColors::as_array`].
const MAP_COLOR_LETTERS: [char; 8] = ['a', 'b', 'c', 'd', 'e', 'f', 'g', 'h'];

/// One encoded frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncodedFrame {
    /// Hash of the commands. The bridge sends back the id it is showing, so an unchanged frame
    /// does not have to be sent again.
    pub id: String,
    pub commands: String,
    /// Some commands were left out because of [`MAX_FRAME_BYTES`].
    pub truncated: bool,
}

impl Default for EncodedFrame {
    /// An empty frame (blank monitor).
    fn default() -> Self {
        Self {
            id: "0".into(),
            commands: String::new(),
            truncated: false,
        }
    }
}

/// Encodes frames. Remembers which map colours have been sent, because they persist between
/// frames in the game and have to be sent again when a script sets one back to its default.
#[derive(Clone, Debug, Default)]
pub struct FrameEncoder {
    map_colors_used: [bool; 8],
}

/// Three decimals are far below a pixel (and 1 mm for map coordinates).
fn num(v: f64) -> String {
    let s = format!("{:.3}", v.clamp(-1e9, 1e9));
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s == "-0" { "0".into() } else { s.to_owned() }
}

fn command(letter: char, args: &[f64]) -> String {
    let args: Vec<_> = args.iter().map(|&v| num(v)).collect();
    format!("{letter}{}", args.join(","))
}

fn color(letter: char, c: Rgba) -> String {
    command(letter, &[c.r, c.g, c.b, c.a])
}

fn text(s: &str) -> String {
    let mut out = String::from("'");
    for b in s.bytes() {
        if (b' '..=b'~').contains(&b) && !matches!(b, b'%' | b',' | b'|') {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

fn fnv1a(s: &str) -> u32 {
    s.bytes()
        .fold(0x811c_9dc5, |h, b| (h ^ b as u32).wrapping_mul(0x0100_0193))
}

impl FrameEncoder {
    pub fn encode(&mut self, frame: &[DrawCall]) -> EncodedFrame {
        let mut out = String::new();
        let mut truncated = false;
        let mut current_color = None;
        let mut current_map: Option<[Rgba; 8]> = None;
        for call in frame {
            let mut cmds = Vec::new();
            // drawMap uses the map colours, everything else the draw colour.
            if let Shape::Map { colors, .. } = &call.shape {
                let new = colors.as_array();
                let defaults = MapColors::default().as_array();
                for i in 0..new.len() {
                    self.map_colors_used[i] |= new[i] != defaults[i];
                    let changed = current_map.is_none_or(|old| old[i] != new[i]);
                    if self.map_colors_used[i] && changed {
                        cmds.push(color(MAP_COLOR_LETTERS[i], new[i]));
                    }
                }
                current_map = Some(new);
            } else if current_color != Some(call.color) {
                cmds.push(color('K', call.color));
                current_color = Some(call.color);
            }
            cmds.push(shape(&call.shape));
            let cmds = cmds.join("|");
            if out.len() + cmds.len() + 1 > MAX_FRAME_BYTES {
                truncated = true;
                break;
            }
            if !out.is_empty() {
                out.push('|');
            }
            out.push_str(&cmds);
        }
        if out.is_empty() {
            return EncodedFrame {
                truncated,
                ..Default::default()
            };
        }
        EncodedFrame {
            id: format!("{:08x}", fnv1a(&out)),
            commands: out,
            truncated,
        }
    }
}

fn shape(shape: &Shape) -> String {
    match shape {
        Shape::Clear => "C".into(),
        Shape::Line { x1, y1, x2, y2 } => command('L', &[*x1, *y1, *x2, *y2]),
        Shape::Rect { x, y, w, h, filled } => {
            command(if *filled { 'S' } else { 'R' }, &[*x, *y, *w, *h])
        }
        Shape::Circle { x, y, r, filled } => {
            command(if *filled { 'P' } else { 'O' }, &[*x, *y, *r])
        }
        Shape::Triangle {
            x1,
            y1,
            x2,
            y2,
            x3,
            y3,
            filled,
        } => command(
            if *filled { 'U' } else { 'T' },
            &[*x1, *y1, *x2, *y2, *x3, *y3],
        ),
        Shape::Text { x, y, text: t } => format!("{},{}", command('X', &[*x, *y]), text(t)),
        Shape::TextBox {
            x,
            y,
            w,
            h,
            text: t,
            h_align,
            v_align,
        } => format!(
            "{},{},{},{}",
            command('B', &[*x, *y, *w, *h]),
            text(t),
            num(*h_align),
            num(*v_align)
        ),
        Shape::Map { x, y, zoom, .. } => command('M', &[*x, *y, *zoom]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(shape: Shape) -> DrawCall {
        DrawCall {
            color: Rgba::WHITE,
            shape,
        }
    }

    #[test]
    fn numbers_are_short() {
        assert_eq!(num(12.0), "12");
        assert_eq!(num(100.0), "100");
        assert_eq!(num(0.1 + 0.2), "0.3");
        assert_eq!(num(-0.0001), "0");
        assert_eq!(num(-1.5), "-1.5");
        assert_eq!(num(1e300), "1000000000");
    }

    #[test]
    fn colour_is_only_sent_when_it_changes() {
        let red = Rgba::new(255.0, 0.0, 0.0, 128.0);
        let mut frame = vec![call(Shape::Clear), call(Shape::Clear)];
        frame.push(DrawCall {
            color: red,
            shape: Shape::Clear,
        });
        let e = FrameEncoder::default().encode(&frame);
        assert_eq!(e.commands, "K255,255,255,255|C|C|K255,0,0,128|C");
    }

    #[test]
    fn text_is_escaped() {
        assert_eq!(text("a|b,c%\n\u{e9}"), "'a%7Cb%2Cc%25%0A%C3%A9");
        assert_eq!(text(""), "'");
    }

    #[test]
    fn ids_follow_the_content() {
        let mut enc = FrameEncoder::default();
        let a = enc.encode(&[call(Shape::Clear)]);
        assert_eq!(a, enc.encode(&[call(Shape::Clear)]));
        assert_ne!(a.id, enc.encode(&[]).id);
        assert_eq!(enc.encode(&[]), EncodedFrame::default());
    }

    #[test]
    fn map_colours_are_sent_once_changed() {
        let map = |colors| {
            call(Shape::Map {
                x: 0.0,
                y: 0.0,
                zoom: 1.0,
                colors,
            })
        };
        let mut enc = FrameEncoder::default();
        // Untouched colours are left to the game's own defaults.
        assert_eq!(enc.encode(&[map(MapColors::default())]).commands, "M0,0,1");
        let red = MapColors {
            ocean: Rgba::new(255.0, 0.0, 0.0, 255.0),
            ..Default::default()
        };
        assert_eq!(enc.encode(&[map(red)]).commands, "a255,0,0,255|M0,0,1");
        // Set back to the default: the game still has red, so it has to be told.
        assert_eq!(
            enc.encode(&[map(MapColors::default())]).commands,
            "a16,40,44,255|M0,0,1"
        );
    }

    #[test]
    fn long_frames_are_cut_at_a_command() {
        let line = call(Shape::Line {
            x1: 1.0,
            y1: 2.0,
            x2: 3.0,
            y2: 4.0,
        });
        let e = FrameEncoder::default().encode(&vec![line; 20000]);
        assert!(e.truncated && e.commands.len() <= MAX_FRAME_BYTES);
        assert!(e.commands.ends_with("|L1,2,3,4"));
    }
}
