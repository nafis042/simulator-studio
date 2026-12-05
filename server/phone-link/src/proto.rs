//! Wire framing, the stdin command parser and the meaning of each way the helper ends.

/// `[u8 kind][u32 BE length][payload]`
pub fn message(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut m = Vec::with_capacity(5 + payload.len());
    m.push(kind);
    m.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    m.extend_from_slice(payload);
    m
}

/// Lines the plugin writes to stdin. `Keyframe` and the touch lines are acted on; `Home`, `Key` and `Wifi` come with later tasks.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Command {
    Down(f32, f32),
    Move(f32, f32),
    Up(f32, f32),
    Lift(f32, f32),
    Home,
    Key(bool, u8),
    Keyframe,
    Wifi,
}

pub fn parse(line: &str) -> Option<Command> {
    use Command::*;
    let num = |s: &str| s.parse::<f32>().ok().filter(|v| (0.0..=1.0).contains(v)); // NaN and inf fail
    let w: Vec<&str> = line.split_whitespace().collect();
    Some(match w[..] {
        [k @ ("down" | "move" | "up" | "lift"), x, y] => {
            let (x, y) = (num(x)?, num(y)?);
            match k {
                "down" => Down(x, y),
                "move" => Move(x, y),
                "up" => Up(x, y),
                _ => Lift(x, y),
            }
        }
        ["button", "home"] => Home,
        ["key", d @ ("down" | "up"), n] => Key(d == "down", n.parse().ok()?),
        ["keyframe"] => Keyframe,
        ["wifi", "on"] => Wifi,
        _ => return None,
    })
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Cause {
    NotListed,
    LockdownRefused,
    ConnectTimeout,
    ServiceTimeout,
    NoDisplayService,
    InUse,
    StartRefused,
    Silent,
    Starved,
    Other,
}

/// `1` = broken (the plugin starts a fallback), `7` = not now (shown, never a fallback).
pub fn end_kind(cause: Cause, usb: bool, seen_rtp: bool) -> u8 {
    use Cause::*;
    match cause {
        Starved => 1,
        ConnectTimeout if usb && !seen_rtp => 1,
        ServiceTimeout | NoDisplayService | StartRefused | Other if !seen_rtp => 1,
        _ => 7,
    }
}

#[cfg(test)]
mod tests {
    use super::{Cause::*, Command::*, *};

    #[test]
    fn parses_lines() {
        assert_eq!(parse("down 0.5 0.25"), Some(Down(0.5, 0.25)));
        for bad in ["down nan 0", "down 1.5 0", "down 1", "reboot", "button power", "key down 256", "key sideways 4"] {
            assert_eq!(parse(bad), None, "{bad}");
        }
        assert_eq!(parse("button home"), Some(Home));
        assert_eq!(parse("key up 4"), Some(Key(false, 4)));
        assert_eq!(parse("lift 0 1"), Some(Lift(0.0, 1.0)));
        assert_eq!(parse("keyframe"), Some(Keyframe));
        assert_eq!(parse("wifi on"), Some(Wifi));
    }

    #[test]
    fn frames_messages() {
        assert_eq!(message(3, b"12"), [3, 0, 0, 0, 2, b'1', b'2']);
    }

    #[test]
    fn classifies_ends() {
        for usb in [true, false] {
            for c in [ServiceTimeout, NoDisplayService, StartRefused, Other] {
                assert_eq!(end_kind(c, usb, false), 1, "{c:?}");
            }
            for c in [Other, Silent, ConnectTimeout, ServiceTimeout] {
                assert_eq!(end_kind(c, usb, true), 7, "{c:?}");
            }
            for seen in [false, true] {
                for c in [LockdownRefused, InUse, NotListed] {
                    assert_eq!(end_kind(c, usb, seen), 7, "{c:?}");
                }
                assert_eq!(end_kind(Starved, usb, seen), 1);
            }
            assert_eq!(end_kind(Silent, usb, false), 7);
        }
        assert_eq!(end_kind(ConnectTimeout, true, false), 1);
        assert_eq!(end_kind(ConnectTimeout, false, false), 7);
    }
}
