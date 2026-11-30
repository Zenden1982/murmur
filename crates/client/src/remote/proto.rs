//! Сообщения управления трансляцией по каналу данных LiveKit (JSON, версия в каждом сообщении).

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// Линии рисования (reliable, по порядку, всем в комнате).
pub const TOPIC_DRAW: &str = "murmur.rc.draw";
/// Запросы, разрешения, состояние (reliable).
pub const TOPIC_RC: &str = "murmur.rc";
/// Положение указки (lossy).
pub const TOPIC_PTR: &str = "murmur.rc.ptr";
/// Ввод управляющего (reliable, по порядку).
pub const TOPIC_IN: &str = "murmur.rc.in";
pub const VERSION: u8 = 1;
pub const MAX_PAYLOAD: usize = 1024;

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, PartialOrd, Ord, Hash)]
pub enum Level {
    Pointer,
    Control,
}

/// Случайный идентификатор выданного доступа: команды со старой сессией отбрасываются.
#[derive(Clone, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub struct Session(pub String);

impl Session {
    pub fn random() -> Session {
        let mut b = [0u8; 16];
        getrandom::fill(&mut b).expect("getrandom");
        Session(b.iter().map(|x| format!("{x:02x}")).collect())
    }

    fn valid(&self) -> bool {
        self.0.len() == 32 && self.0.bytes().all(|c| c.is_ascii_hexdigit())
    }
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct StateEntry {
    pub who: String,
    pub level: Level,
    pub controlling: bool,
    pub paused: bool,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(tag = "t")]
pub enum RcMsg {
    Request { level: Level },
    Grant {
        level: Level,
        session: Session,
        /// Стример умеет показывать рисование (старые версии поле не присылают).
        #[serde(default)]
        draw: bool,
    },
    Deny,
    Revoke,
    Take { session: Session, on: bool },
    State {
        entries: Vec<StateEntry>,
        layout: String,
        #[serde(default)]
        draw: bool,
    },
    /// Стример → управляющему: почему ввод не выполнен («кликни в окно», «окно от администратора»).
    Notice { text: String },
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct PtrMsg {
    pub s: Session,
    pub x: f32,
    pub y: f32,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Btn {
    L,
    R,
    M,
    X1,
    X2,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Debug)]
#[serde(tag = "t")]
pub enum InputEv {
    Button { b: Btn, down: bool, x: f32, y: f32 },
    Wheel { dx: i16, dy: i16, x: f32, y: f32 },
    Key { sc: u16, ext: bool, down: bool },
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct InMsg {
    pub s: Session,
    pub seq: u64,
    pub ev: InputEv,
}

/// Точка линии: доля ширины и высоты картинки, 0..=65535.
pub type Pt = (u16, u16);
/// Точек в одном сообщении (чтобы уместиться в `MAX_PAYLOAD`).
pub const MAX_BATCH: usize = 48;

pub fn quant(x: f32, y: f32) -> Pt {
    let q = |v: f32| (v.clamp(0.0, 1.0) * 65535.0).round() as u16;
    (q(x), q(y))
}

pub fn unquant(p: Pt) -> (f32, f32) {
    (p.0 as f32 / 65535.0, p.1 as f32 / 65535.0)
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(tag = "t")]
pub enum DrawOp {
    /// Новая линия; `keep` — не исчезает сама.
    Start { id: u32, keep: bool, p: Pt },
    Points { id: u32, p: Vec<Pt> },
    End { id: u32 },
    /// Стереть свои линии.
    Clear,
    /// «Я на связи»: в режиме рисования вместо повтора указки (тот мог бы сдвинуть курсор друга).
    Ping,
    /// Стример стёр все рисунки.
    HostClear,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct DrawMsg {
    /// Чья трансляция (identity стримера).
    pub to: String,
    /// Сессия рисующего (у `HostClear` нет).
    pub s: Option<Session>,
    pub op: DrawOp,
}

#[derive(Serialize, Deserialize)]
struct Env<T> {
    v: u8,
    #[serde(flatten)]
    m: T,
}

#[derive(Serialize)]
struct EnvRef<'a, T> {
    v: u8,
    #[serde(flatten)]
    m: &'a T,
}

pub fn encode<T: Serialize>(msg: &T) -> Vec<u8> {
    serde_json::to_vec(&EnvRef { v: VERSION, m: msg }).unwrap_or_default()
}

fn decode<T: DeserializeOwned>(b: &[u8]) -> Option<T> {
    if b.len() > MAX_PAYLOAD {
        return None;
    }
    let e: Env<T> = serde_json::from_slice(b).ok()?;
    (e.v == VERSION).then_some(e.m)
}

fn coord(v: f32) -> bool {
    v.is_finite() && (0.0..=1.0).contains(&v)
}

pub fn decode_rc(b: &[u8]) -> Option<RcMsg> {
    let m: RcMsg = decode(b)?;
    let ok = match &m {
        RcMsg::Grant { session, .. } | RcMsg::Take { session, .. } => session.valid(),
        _ => true,
    };
    ok.then_some(m)
}

pub fn decode_ptr(b: &[u8]) -> Option<PtrMsg> {
    let m: PtrMsg = decode(b)?;
    (m.s.valid() && coord(m.x) && coord(m.y)).then_some(m)
}

pub fn decode_in(b: &[u8]) -> Option<InMsg> {
    let m: InMsg = decode(b)?;
    let ok = match m.ev {
        InputEv::Button { x, y, .. } | InputEv::Wheel { x, y, .. } => coord(x) && coord(y),
        InputEv::Key { .. } => true,
    };
    (m.s.valid() && ok).then_some(m)
}

pub fn decode_draw(b: &[u8]) -> Option<DrawMsg> {
    let m: DrawMsg = decode(b)?;
    let session = matches!(m.op, DrawOp::HostClear) || m.s.as_ref().is_some_and(Session::valid);
    let points = match &m.op {
        DrawOp::Points { p, .. } => (1..=MAX_BATCH).contains(&p.len()),
        _ => true,
    };
    (session && points).then_some(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all_rc() -> Vec<RcMsg> {
        let s = Session("0123456789abcdef0123456789abcdef".into());
        vec![
            RcMsg::Request { level: Level::Pointer },
            RcMsg::Grant { level: Level::Control, session: s.clone(), draw: true },
            RcMsg::Deny,
            RcMsg::Revoke,
            RcMsg::Take { session: s, on: true },
            RcMsg::State {
                entries: vec![StateEntry { who: "a".into(), level: Level::Control, controlling: true, paused: false }],
                layout: "RU".into(),
                draw: true,
            },
            RcMsg::Notice { text: "кликни в окно".into() },
        ]
    }

    #[test]
    fn roundtrip_all_messages() {
        for m in all_rc() {
            assert_eq!(decode_rc(&encode(&m)), Some(m));
        }
        let s = Session::random();
        let p = PtrMsg { s: s.clone(), x: 0.25, y: 1.0 };
        assert_eq!(decode_ptr(&encode(&p)), Some(p));
        for ev in [
            InputEv::Button { b: Btn::X2, down: true, x: 0.0, y: 0.5 },
            InputEv::Wheel { dx: 0, dy: -120, x: 0.1, y: 0.2 },
            InputEv::Key { sc: 0x1E, ext: false, down: true },
        ] {
            let m = InMsg { s: s.clone(), seq: 7, ev };
            assert_eq!(decode_in(&encode(&m)), Some(m));
        }
    }

    #[test]
    fn rejects_wrong_version() {
        assert_eq!(decode_rc(br#"{"v":2,"t":"Deny"}"#), None);
        assert_eq!(decode_rc(br#"{"t":"Deny"}"#), None);
        assert_eq!(decode_rc(br#"{"v":1,"t":"Deny"}"#), Some(RcMsg::Deny));
    }

    #[test]
    fn rejects_oversized() {
        let mut big = br#"{"v":1,"t":"State","entries":[],"layout":""#.to_vec();
        big.resize(1030, b'x');
        big.extend_from_slice(br#""}"#);
        assert!(big.len() > MAX_PAYLOAD);
        assert_eq!(decode_rc(&big), None);
    }

    #[test]
    fn rejects_bad_coords() {
        let s = "0123456789abcdef0123456789abcdef";
        let ok = format!(r#"{{"v":1,"s":"{s}","x":0.5,"y":0.5}}"#);
        assert!(decode_ptr(ok.as_bytes()).is_some());
        for bad in [r#""x":1.5,"y":0.5"#, r#""x":-0.1,"y":0.5"#, r#""x":0.5,"y":1e39"#, r#""x":"NaN","y":0.5"#] {
            let j = format!(r#"{{"v":1,"s":"{s}",{bad}}}"#);
            assert_eq!(decode_ptr(j.as_bytes()), None, "{j}");
        }
        let j = format!(r#"{{"v":1,"s":"{s}","seq":1,"ev":{{"t":"Button","b":"L","down":true,"x":2.0,"y":0.0}}}}"#);
        assert_eq!(decode_in(j.as_bytes()), None);
    }

    #[test]
    fn rejects_bad_session() {
        assert_eq!(decode_ptr(br#"{"v":1,"s":"short","x":0.5,"y":0.5}"#), None);
    }

    #[test]
    fn draw_roundtrip_and_max_size() {
        let s = Session::random();
        let to = "u".repeat(64);
        for op in [
            DrawOp::Start { id: 1, keep: true, p: (0, 65535) },
            DrawOp::Points { id: u32::MAX, p: vec![(65535, 65535); MAX_BATCH] },
            DrawOp::End { id: 1 },
            DrawOp::Clear,
            DrawOp::Ping,
        ] {
            let m = DrawMsg { to: to.clone(), s: Some(s.clone()), op };
            let b = encode(&m);
            assert!(b.len() <= MAX_PAYLOAD, "{}", b.len());
            assert_eq!(decode_draw(&b), Some(m));
        }
        let m = DrawMsg { to, s: None, op: DrawOp::HostClear };
        assert_eq!(decode_draw(&encode(&m)), Some(m));
        assert_eq!(unquant(quant(0.0, 1.0)), (0.0, 1.0));
        assert!((unquant(quant(0.3, 0.7)).0 - 0.3).abs() < 0.0001);
        assert_eq!(quant(-1.0, 2.0), (0, 65535));
    }

    #[test]
    fn draw_rejects_bad() {
        let msg = |s: Option<Session>, op| encode(&DrawMsg { to: "a".into(), s, op });
        let ok = Some(Session::random());
        assert!(decode_draw(&msg(None, DrawOp::Clear)).is_none(), "без сессии");
        assert!(decode_draw(&msg(Some(Session("short".into())), DrawOp::Ping)).is_none());
        assert!(decode_draw(&msg(ok.clone(), DrawOp::Points { id: 1, p: vec![] })).is_none());
        assert!(decode_draw(&msg(ok, DrawOp::Points { id: 1, p: vec![(1, 1); MAX_BATCH + 1] })).is_none());
    }

    /// Старые клиенты (≤ 0.5.1) не знают поля draw; новые понимают сообщения без него.
    #[test]
    fn old_peer_compat() {
        #[derive(Deserialize, PartialEq, Debug)]
        #[serde(tag = "t")]
        enum OldRc {
            Grant { level: Level, session: Session },
            State { entries: Vec<StateEntry>, layout: String },
        }
        let s = Session::random();
        let g = encode(&RcMsg::Grant { level: Level::Pointer, session: s.clone(), draw: true });
        assert_eq!(decode::<OldRc>(&g), Some(OldRc::Grant { level: Level::Pointer, session: s.clone() }));
        let st = encode(&RcMsg::State { entries: vec![], layout: "RU".into(), draw: true });
        assert_eq!(decode::<OldRc>(&st), Some(OldRc::State { entries: vec![], layout: "RU".into() }));
        let old = format!(r#"{{"v":1,"t":"Grant","level":"Pointer","session":"{}"}}"#, s.0);
        assert_eq!(decode_rc(old.as_bytes()), Some(RcMsg::Grant { level: Level::Pointer, session: s, draw: false }));
        let old = br#"{"v":1,"t":"State","entries":[],"layout":"RU"}"#;
        assert_eq!(decode_rc(old), Some(RcMsg::State { entries: vec![], layout: "RU".into(), draw: false }));
    }

    #[test]
    fn session_random_is_32_hex_and_differs() {
        let a = Session::random();
        let b = Session::random();
        assert_eq!(a.0.len(), 32);
        assert!(a.0.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }
}
