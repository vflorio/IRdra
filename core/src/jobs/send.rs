//! The body of `POST /channels/{n}/send`, parsed straight into keys for the scheduler.
//!
//! ```json
//! { "id": "tv-off", "keys": [{ "code": "nec1:4:8", "holdMs": 800 }, { "raw": { … } }], "keyDelayMs": 250 }
//! ```
//!
//! A raw frame is up to 512 numbers, so it is never held whole on the stack: its numbers are
//! validated one by one as the parser reads them, straight into the blocks of the [`RawPool`]. Every
//! slot taken is remembered, so that a request refused halfway gives them all back: either the
//! whole request becomes a job, or nothing is kept.

use core::fmt;
use core::num::NonZeroU8;

use serde::de::{DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde_json_core::de::Deserializer;

use crate::channel::InvalidChannel;
use crate::ir::code::{Code, CodeError};
use crate::ir::signal::{CARRIER_MAX_HZ, CARRIER_MIN_HZ, Part, RawError};
use crate::jobs::key::{Filled, HOLD_MAX_MS, KEY_DELAY_MAX_MS, Key, RAW_BLOCKS, RawKey, RawPool, Slot, Source};
use crate::jobs::sched::{KEYS_MAX, Keys};

/// Longest `id`.
pub const ID_MAX: usize = 32;
/// `keyDelayMs` when the request does not give one.
pub const KEY_DELAY_DEFAULT_MS: u32 = 250;

pub type Id = heapless::String<ID_MAX>;
/// A field name quoted in an error, cut to this length.
pub type Name = heapless::String<24>;

/// A request ready for the scheduler.
#[derive(Debug, PartialEq, Eq)]
pub struct SendJob {
    pub id: Option<Id>,
    /// Only in the lines of the control connection: over HTTP it is in the path.
    pub channel: Option<u8>,
    pub keys: Keys<Key>,
    pub key_delay_ms: u32,
}

/// Why a send request was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SendError {
    /// Not JSON, or not of the expected shape.
    Json(serde_json_core::de::Error),
    UnknownField(Name),
    IdTooLong,
    /// On the control connection, where both must be given.
    NoId,
    NoChannel,
    Channel(InvalidChannel),
    NoKeys,
    TooManyKeys,
    KeyDelayTooLong,
    Key {
        index: usize,
        error: KeyError,
    },
    /// The raw frames do not fit in the pool now: retry later.
    PoolFull,
    /// The channel has as many jobs as it may: retry later.
    LaneFull,
    /// The queue all channels share has no room for the job now: retry later.
    QueueFull,
}

/// What is wrong with one key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyError {
    /// Neither or both of `code` and `raw`.
    CodeOrRaw,
    UnknownField(Name),
    Code(CodeError),
    Raw(RawError),
    MissingCarrier,
    MissingIntro,
    HoldTooLong,
}

impl SendError {
    /// Whether the client may retry the same request later (`503`), rather than fix it (`400`).
    pub fn is_busy(&self) -> bool {
        matches!(self, Self::PoolFull | Self::LaneFull | Self::QueueFull)
    }
}

impl fmt::Display for SendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Json(e) => write!(f, "malformed request: {e}"),
            Self::UnknownField(name) => write!(f, "unknown field `{name}`"),
            Self::IdTooLong => write!(f, "id longer than {ID_MAX} bytes"),
            Self::NoId => f.write_str("id missing"),
            Self::NoChannel => f.write_str("channel missing"),
            Self::Channel(e) => write!(f, "{e}"),
            Self::NoKeys => f.write_str("no keys"),
            Self::TooManyKeys => write!(f, "more than {KEYS_MAX} keys"),
            Self::KeyDelayTooLong => write!(f, "keyDelayMs over {KEY_DELAY_MAX_MS}"),
            Self::Key { index, error } => write!(f, "keys[{index}]: {error}"),
            Self::PoolFull => f.write_str("no room for the raw frames on the board, retry later"),
            Self::LaneFull => f.write_str("the channel's queue is full, retry later"),
            Self::QueueFull => f.write_str("the board's queue is full, retry later"),
        }
    }
}

impl fmt::Display for KeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CodeOrRaw => f.write_str("needs either code or raw"),
            Self::UnknownField(name) => write!(f, "unknown field `{name}`"),
            Self::Code(e) => write!(f, "code: {e}"),
            Self::Raw(e) => write!(f, "raw: {e}"),
            Self::MissingCarrier => f.write_str("raw: carrierHz missing"),
            Self::MissingIntro => f.write_str("raw: intro missing"),
            Self::HoldTooLong => write!(f, "holdMs over {HOLD_MAX_MS}"),
        }
    }
}

/// Parses a send request. Raw frames go into `pool`; on error, nothing stays in it.
pub fn parse_send(body: &[u8], pool: &mut RawPool) -> Result<SendJob, SendError> {
    parse_into(body, pool, |ctx, de| JobSeed { ctx, addressed: false }.deserialize(de)).map_err(|(error, _)| error)
}

/// Parses the whole of `body` with `parse`. On error, what it put in `pool` is taken out again, and
/// the `id` is returned too, if it was read before the error.
pub(crate) fn parse_into<'b, T>(
    body: &'b [u8],
    pool: &mut RawPool,
    parse: impl FnOnce(&mut Ctx<'_>, &mut Deserializer<'b, '_>) -> Result<T, serde_json_core::de::Error>,
) -> Result<T, (SendError, Option<Id>)> {
    let mut ctx = Ctx { pool, error: None, taken: heapless::Vec::new(), key: 0, id: None };
    let mut de = Deserializer::new(body, None);
    let parsed = parse(&mut ctx, &mut de).and_then(|value| de.end().map(|_| value));
    parsed.map_err(|json| {
        ctx.taken.iter().for_each(|&slot| ctx.pool.release_id(slot));
        (ctx.error.take().unwrap_or(SendError::Json(json)), ctx.id.take())
    })
}

/// What the visitors share: the pool, the slots taken so far, and the domain error that stopped
/// the parse (serde only carries its own errors).
pub(crate) struct Ctx<'p> {
    pool: &'p mut RawPool,
    error: Option<SendError>,
    taken: heapless::Vec<NonZeroU8, RAW_BLOCKS>,
    /// Index of the key being parsed.
    key: usize,
    id: Option<Id>,
}

impl Ctx<'_> {
    /// Records why the parse stops, and returns the error that stops it.
    pub(crate) fn fail<E: serde::de::Error>(&mut self, error: SendError) -> E {
        self.error.get_or_insert(error);
        E::custom("")
    }

    fn fail_key<E: serde::de::Error>(&mut self, error: KeyError) -> E {
        let index = self.key;
        self.fail(SendError::Key { index, error })
    }

    /// Refuses a field given twice: the slots of the first would be lost.
    fn once<T, E: serde::de::Error>(&mut self, field: &Option<T>) -> Result<(), E> {
        if field.is_some() { Err(E::custom("")) } else { Ok(()) }
    }

    pub(crate) fn unknown<E: serde::de::Error>(&mut self, field: &str, in_key: bool) -> E {
        let mut name = Name::new();
        for c in field.chars() {
            if name.push(c).is_err() {
                break;
            }
        }
        if in_key { self.fail_key(KeyError::UnknownField(name)) } else { self.fail(SendError::UnknownField(name)) }
    }
}

pub(crate) struct JobSeed<'c, 'p> {
    pub ctx: &'c mut Ctx<'p>,
    /// Whether the request says its channel.
    pub addressed: bool,
}

impl<'de> DeserializeSeed<'de> for JobSeed<'_, '_> {
    type Value = SendJob;

    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<SendJob, D::Error> {
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for JobSeed<'_, '_> {
    type Value = SendJob;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a send request")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<SendJob, A::Error> {
        let Self { ctx, addressed } = self;
        let (mut channel, mut keys, mut key_delay_ms) = (None, None, KEY_DELAY_DEFAULT_MS);
        while let Some(field) = map.next_key::<&str>()? {
            match field {
                "id" => {
                    let text: &str = map.next_value()?;
                    ctx.id = Some(Id::try_from(text).map_err(|_| ctx.fail(SendError::IdTooLong))?);
                }
                "channel" if addressed => channel = Some(map.next_value()?),
                "keys" => {
                    ctx.once(&keys)?;
                    keys = Some(map.next_value_seed(KeysSeed(ctx))?);
                }
                "keyDelayMs" => {
                    key_delay_ms = map.next_value()?;
                    if key_delay_ms > KEY_DELAY_MAX_MS {
                        return Err(ctx.fail(SendError::KeyDelayTooLong));
                    }
                }
                other => return Err(ctx.unknown(other, false)),
            }
        }
        let keys = keys.filter(|k: &Keys<Key>| !k.is_empty()).ok_or_else(|| ctx.fail(SendError::NoKeys))?;
        Ok(SendJob { id: ctx.id.clone(), channel, keys, key_delay_ms })
    }
}

struct KeysSeed<'c, 'p>(&'c mut Ctx<'p>);

impl<'de> DeserializeSeed<'de> for KeysSeed<'_, '_> {
    type Value = Keys<Key>;

    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<Keys<Key>, D::Error> {
        deserializer.deserialize_seq(self)
    }
}

impl<'de> Visitor<'de> for KeysSeed<'_, '_> {
    type Value = Keys<Key>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a list of keys")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Keys<Key>, A::Error> {
        let ctx = self.0;
        let mut keys = Keys::new();
        loop {
            ctx.key = keys.len();
            let Some(key) = seq.next_element_seed(KeySeed(ctx))? else { return Ok(keys) };
            keys.push_back(key).map_err(|_| ctx.fail(SendError::TooManyKeys))?;
        }
    }
}

struct KeySeed<'c, 'p>(&'c mut Ctx<'p>);

impl<'de> DeserializeSeed<'de> for KeySeed<'_, '_> {
    type Value = Key;

    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<Key, D::Error> {
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for KeySeed<'_, '_> {
    type Value = Key;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a key")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Key, A::Error> {
        let ctx = self.0;
        let (mut source, mut hold_ms) = (None, 0);
        while let Some(field) = map.next_key::<&str>()? {
            let value = match field {
                "code" => {
                    let text: &str = map.next_value()?;
                    Source::Code(text.parse::<Code>().map_err(|e| ctx.fail_key(KeyError::Code(e)))?)
                }
                "raw" => Source::Raw(map.next_value_seed(RawSeed(ctx))?),
                "holdMs" => {
                    hold_ms = map.next_value()?;
                    if hold_ms > HOLD_MAX_MS {
                        return Err(ctx.fail_key(KeyError::HoldTooLong));
                    }
                    continue;
                }
                other => return Err(ctx.unknown(other, true)),
            };
            if source.replace(value).is_some() {
                return Err(ctx.fail_key(KeyError::CodeOrRaw));
            }
        }
        let source = source.ok_or_else(|| ctx.fail_key(KeyError::CodeOrRaw))?;
        Ok(Key { source, hold_ms })
    }
}

struct RawSeed<'c, 'p>(&'c mut Ctx<'p>);

impl<'de> DeserializeSeed<'de> for RawSeed<'_, '_> {
    type Value = RawKey;

    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<RawKey, D::Error> {
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for RawSeed<'_, '_> {
    type Value = RawKey;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a raw key")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<RawKey, A::Error> {
        let ctx = self.0;
        let (mut carrier_hz, mut intro, mut repeat, mut min_repeats) = (None, None, None, 0u8);
        while let Some(field) = map.next_key::<&str>()? {
            match field {
                "carrierHz" => carrier_hz = Some(map.next_value::<u32>()?),
                "intro" => {
                    ctx.once(&intro)?;
                    intro = Some(map.next_value_seed(FrameSeed(ctx, Part::Intro))?);
                }
                "repeat" => {
                    ctx.once(&repeat)?;
                    repeat = Some(map.next_value_seed(FrameSeed(ctx, Part::Repeat))?);
                }
                "minRepeats" => min_repeats = map.next_value()?,
                other => return Err(ctx.unknown(other, true)),
            }
        }
        // Slots already filled are released by `parse_send` if anything below fails.
        let carrier_hz = carrier_hz.ok_or_else(|| ctx.fail_key(KeyError::MissingCarrier))?;
        if !(CARRIER_MIN_HZ..=CARRIER_MAX_HZ).contains(&carrier_hz) {
            return Err(ctx.fail_key(KeyError::Raw(RawError::Carrier(carrier_hz))));
        }
        let intro = intro.ok_or_else(|| ctx.fail_key(KeyError::MissingIntro))?;
        if repeat.is_none() && min_repeats > 0 {
            return Err(ctx.fail_key(KeyError::Raw(RawError::MinRepeatsWithoutRepeat)));
        }
        Ok(RawKey { carrier_hz, intro, repeat, min_repeats })
    }
}

/// One raw frame, read number by number into a pool slot.
struct FrameSeed<'c, 'p>(&'c mut Ctx<'p>, Part);

impl<'de> DeserializeSeed<'de> for FrameSeed<'_, '_> {
    type Value = Slot;

    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<Slot, D::Error> {
        deserializer.deserialize_seq(self)
    }
}

impl<'de> Visitor<'de> for FrameSeed<'_, '_> {
    type Value = Slot;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a list of durations in microseconds")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Slot, A::Error> {
        let FrameSeed(ctx, part) = self;
        let filled = ctx.pool.fill(part, |filler| {
            while let Some(us) = seq.next_element::<u32>().map_err(Filled::Source)? {
                filler.push(us)?;
            }
            Ok(())
        });
        let slot = filled.map_err(|stop| match stop {
            Filled::Full => ctx.fail(SendError::PoolFull),
            Filled::Raw(e) => ctx.fail_key(KeyError::Raw(e)),
            Filled::Source(e) => e,
        })?;
        // A slot has a block at least, so `taken` always has room.
        let _ = ctx.taken.push(slot.id());
        Ok(slot)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::encode::Toggle;
    use crate::jobs::key::RawKey;

    fn release(job: SendJob, pool: &mut RawPool) {
        job.keys.into_iter().for_each(|key| key.release(pool));
    }

    fn parse(body: &str) -> (Result<SendJob, SendError>, RawPool) {
        let mut pool = RawPool::new();
        let parsed = parse_send(body.as_bytes(), &mut pool);
        (parsed, pool)
    }

    fn refused(body: &str) -> SendError {
        let (parsed, pool) = parse(body);
        // Nothing stays in the pool after a refusal.
        assert_eq!(pool.free_blocks(), RAW_BLOCKS, "{body}");
        parsed.unwrap_err()
    }

    fn code(text: &str) -> Source {
        Source::Code(text.parse().unwrap())
    }

    #[test]
    fn code_keys_with_defaults() {
        let (job, _) = parse(r#"{"keys":[{"code":"nec1:4:8"},{"code":"rc5:5:35","holdMs":800}]}"#);
        let job = job.unwrap();
        assert_eq!((job.id, job.key_delay_ms), (None, KEY_DELAY_DEFAULT_MS));
        let keys: Vec<Key> = job.keys.into_iter().collect();
        assert_eq!(
            keys,
            [Key { source: code("nec1:4:8"), hold_ms: 0 }, Key { source: code("rc5:5:35"), hold_ms: 800 }]
        );
    }

    #[test]
    fn raw_keys_go_into_the_pool() {
        let body = r#"{ "id": "tv-off", "keyDelayMs": 100, "keys": [
            { "raw": { "carrierHz": 38000, "intro": [9000, 4500, 560, 40000], "repeat": [9000, 2250, 560, 96000], "minRepeats": 1 } },
            { "code": "sony12:1:51" },
            { "holdMs": 300, "raw": { "intro": [560, 560, 560, 70000], "carrierHz": 40000 } } ] }"#;
        let (job, mut pool) = parse(body);
        let job = job.unwrap();
        assert_eq!((job.id.as_deref(), job.key_delay_ms, job.keys.len()), (Some("tv-off"), 100, 3));
        assert_eq!(pool.free_blocks(), RAW_BLOCKS - 3);
        let Source::Raw(RawKey { carrier_hz, intro, repeat: Some(repeat), min_repeats }) =
            &job.keys.front().unwrap().source
        else {
            panic!()
        };
        assert_eq!((*carrier_hz, *min_repeats), (38_000, 1));
        assert_ne!(intro, repeat);
        let signal = job.keys.front().unwrap().signal(Toggle::default(), &pool).unwrap();
        assert_eq!((signal.intro().durations(), signal.intro().gap_us()), (&[9000, 4500, 560][..], 40_000));
        assert_eq!(signal.repeat().unwrap().gap_us(), 96_000);
        assert_eq!(job.keys.iter().nth(2).unwrap().hold_ms, 300);
        release(job, &mut pool);
        assert_eq!(pool.free_blocks(), RAW_BLOCKS);
    }

    #[test]
    fn refusals_name_the_problem() {
        let key = |index, error| SendError::Key { index, error };
        assert!(matches!(refused(r#"{"keys":[{"code":"nec1:4:8"}"#), SendError::Json(_)));
        assert!(matches!(refused(r#"{"keys":[{"code":8}]}"#), SendError::Json(_)));
        assert!(matches!(refused(r#"{"keys":[{"code":"nec1:4:8"}]} x"#), SendError::Json(_)));
        assert_eq!(refused(r#"{"keys":[]}"#), SendError::NoKeys);
        assert_eq!(refused(r#"{"id":"x"}"#), SendError::NoKeys);
        // Nor is anything kept of a request that is whole, but for what follows it.
        let raw = r#"{"keys":[{"raw":{"carrierHz":38000,"intro":[560,40000]}}]}"#;
        assert!(matches!(refused(&format!("{raw} x")), SendError::Json(_)));
        assert_eq!(refused(r#"{"channel":1}"#), SendError::UnknownField("channel".try_into().unwrap()));
        assert_eq!(refused(r#"{"key":[]}"#), SendError::UnknownField("key".try_into().unwrap()));
        let long_id = format!(r#"{{"id":"{}","keys":[{{"code":"nec1:4:8"}}]}}"#, "x".repeat(ID_MAX + 1));
        assert_eq!(refused(&long_id), SendError::IdTooLong);
        assert_eq!(refused(r#"{"keyDelayMs":10001,"keys":[{"code":"nec1:4:8"}]}"#), SendError::KeyDelayTooLong);
        let many = format!(r#"{{"keys":[{}]}}"#, [r#"{"code":"nec1:4:8"}"#; KEYS_MAX + 1].join(","));
        assert_eq!(refused(&many), SendError::TooManyKeys);

        let k1 = |k: &str| refused(&format!(r#"{{"keys":[{{"code":"nec1:4:8"}},{k}]}}"#));
        assert_eq!(k1(r#"{"code":"nec9:1:1"}"#), key(1, KeyError::Code(CodeError::UnknownProtocol)));
        assert_eq!(k1(r#"{"holdMs":5}"#), key(1, KeyError::CodeOrRaw));
        assert_eq!(k1(r#"{"code":"nec1:4:8","holdMs":10001}"#), key(1, KeyError::HoldTooLong));
        assert_eq!(k1(r#"{"code":"nec1:4:8","hold":1}"#), key(1, KeyError::UnknownField("hold".try_into().unwrap())));
        let raw = r#"{"carrierHz":38000,"intro":[560,40000]}"#;
        assert_eq!(k1(&format!(r#"{{"code":"nec1:4:8","raw":{raw}}}"#)), key(1, KeyError::CodeOrRaw));
        assert_eq!(k1(r#"{"raw":{"intro":[560,40000]}}"#), key(1, KeyError::MissingCarrier));
        assert_eq!(k1(r#"{"raw":{"carrierHz":38000}}"#), key(1, KeyError::MissingIntro));
        assert_eq!(k1(r#"{"raw":{"carrierHz":1,"intro":[560,40000]}}"#), key(1, KeyError::Raw(RawError::Carrier(1))));
        assert_eq!(
            k1(r#"{"raw":{"carrierHz":38000,"intro":[560,40000],"minRepeats":2}}"#),
            key(1, KeyError::Raw(RawError::MinRepeatsWithoutRepeat))
        );
        assert_eq!(
            k1(r#"{"raw":{"carrierHz":38000,"intro":[560,40000],"repeat":[560,0,560,40000]}}"#),
            key(1, KeyError::Raw(RawError::ZeroDuration { part: Part::Repeat, index: 1 }))
        );
        assert_eq!(
            k1(r#"{"raw":{"carrierHz":38000,"intro":[560,500,560]}}"#),
            key(1, KeyError::Raw(RawError::NotMarkSpacePairs(Part::Intro)))
        );
        assert!(matches!(k1(r#"{"raw":{"carrierHz":38000,"intro":[560,-1]}}"#), SendError::Json(_)));
    }

    #[test]
    fn a_field_given_twice_is_refused() {
        let raw = |fields: &str| refused(&format!(r#"{{"keys":[{{"raw":{{"carrierHz":38000,{fields}}}}}]}}"#));
        assert!(matches!(raw(r#""intro":[560,40000],"intro":[560,40000]"#), SendError::Json(_)));
        let twice = raw(r#""intro":[560,40000],"repeat":[560,40000],"repeat":[560,40000]"#);
        assert!(matches!(twice, SendError::Json(_)));
        let keys = r#""keys":[{"raw":{"carrierHz":38000,"intro":[560,40000]}}]"#;
        assert!(matches!(refused(&format!("{{{keys},{keys}}}")), SendError::Json(_)));
    }

    #[test]
    fn a_full_pool_is_a_busy_refusal_and_keeps_nothing() {
        // Every key takes 16 blocks, the most there is.
        let frame = vec!["560"; 511].join(",");
        let key = format!(r#"{{"raw":{{"carrierHz":38000,"intro":[{frame},9],"repeat":[{frame},9]}}}}"#);
        let body = |keys: usize| format!(r#"{{"keys":[{}]}}"#, vec![key.as_str(); keys].join(","));
        let mut pool = RawPool::new();
        let held = parse_send(body(14).as_bytes(), &mut pool).unwrap();
        assert_eq!(pool.free_blocks(), RAW_BLOCKS - 14 * 16);
        // A request that runs out halfway gives back what it took.
        let error = parse_send(body(2).as_bytes(), &mut pool).unwrap_err();
        assert_eq!(error, SendError::PoolFull);
        assert!(error.is_busy());
        assert_eq!(pool.free_blocks(), RAW_BLOCKS - 14 * 16);
        assert!(parse_send(body(1).as_bytes(), &mut pool).is_ok());
        release(held, &mut pool);
        assert_eq!(pool.free_blocks(), RAW_BLOCKS - 16);
    }

    #[test]
    fn messages() {
        assert_eq!(
            SendError::Key { index: 2, error: KeyError::Raw(RawError::MarkTooLong { part: Part::Intro, index: 4 }) }
                .to_string(),
            "keys[2]: raw: intro[4]: mark longer than 20000 us"
        );
        assert_eq!(SendError::NoKeys.to_string(), "no keys");
    }
}
