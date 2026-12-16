//! The body of `POST /channels/{n}/send`, parsed straight into keys for the scheduler.
//!
//! ```json
//! { "id": "tv-off", "keys": [{ "code": "nec1:4:8", "holdMs": 800 }, { "raw": { … } }], "keyDelayMs": 250 }
//! ```
//!
//! A raw frame is up to 512 numbers, so it is never held whole on the stack: its numbers are
//! validated one by one as the parser reads them, straight into a slot of the [`RawPool`]. Every
//! slot taken is remembered, so that a request refused halfway gives them all back: either the
//! whole request becomes a job, or nothing is kept.

use core::fmt;

use serde::de::{DeserializeSeed, MapAccess, SeqAccess, Visitor};

use crate::code::{Code, CodeError};
use crate::key::{Filled, HOLD_MAX_MS, KEY_DELAY_MAX_MS, Key, RAW_SLOTS, RawKey, RawPool, Slot, Source};
use crate::sched::{KEYS_MAX, Keys};
use crate::signal::{CARRIER_MAX_HZ, CARRIER_MIN_HZ, Part, RawError};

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
    NoKeys,
    TooManyKeys,
    KeyDelayTooLong,
    Key {
        index: usize,
        error: KeyError,
    },
    /// The raw frames do not fit in the pool now: retry later.
    PoolFull,
    /// The channel's queue is full: retry later.
    LaneFull,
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
        matches!(self, Self::PoolFull | Self::LaneFull)
    }
}

impl fmt::Display for SendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Json(e) => write!(f, "malformed request: {e}"),
            Self::UnknownField(name) => write!(f, "unknown field `{name}`"),
            Self::IdTooLong => write!(f, "id longer than {ID_MAX} bytes"),
            Self::NoKeys => f.write_str("no keys"),
            Self::TooManyKeys => write!(f, "more than {KEYS_MAX} keys"),
            Self::KeyDelayTooLong => write!(f, "keyDelayMs over {KEY_DELAY_MAX_MS}"),
            Self::Key { index, error } => write!(f, "keys[{index}]: {error}"),
            Self::PoolFull => write!(f, "no room for the raw frames ({RAW_SLOTS} at once on the board), retry later"),
            Self::LaneFull => f.write_str("the channel's queue is full, retry later"),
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
    let mut ctx = Ctx { pool, error: None, taken: heapless::Vec::new(), key: 0 };
    let mut de = serde_json_core::de::Deserializer::new(body, None);
    let parsed = JobSeed(&mut ctx).deserialize(&mut de).and_then(|job| de.end().map(|_| job));
    parsed.map_err(|json| {
        ctx.taken.iter().for_each(|&slot| ctx.pool.release_index(slot));
        ctx.error.take().unwrap_or(SendError::Json(json))
    })
}

/// What the visitors share: the pool, the slots taken so far, and the domain error that stopped
/// the parse (serde only carries its own errors).
struct Ctx<'p> {
    pool: &'p mut RawPool,
    error: Option<SendError>,
    taken: heapless::Vec<u8, RAW_SLOTS>,
    /// Index of the key being parsed.
    key: usize,
}

impl Ctx<'_> {
    /// Records why the parse stops, and returns the error that stops it.
    fn fail<E: serde::de::Error>(&mut self, error: SendError) -> E {
        self.error.get_or_insert(error);
        E::custom("")
    }

    fn fail_key<E: serde::de::Error>(&mut self, error: KeyError) -> E {
        let index = self.key;
        self.fail(SendError::Key { index, error })
    }

    fn unknown<E: serde::de::Error>(&mut self, field: &str, in_key: bool) -> E {
        let mut name = Name::new();
        for c in field.chars() {
            if name.push(c).is_err() {
                break;
            }
        }
        if in_key { self.fail_key(KeyError::UnknownField(name)) } else { self.fail(SendError::UnknownField(name)) }
    }
}

struct JobSeed<'c, 'p>(&'c mut Ctx<'p>);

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
        let ctx = self.0;
        let (mut id, mut keys, mut key_delay_ms) = (None, None, KEY_DELAY_DEFAULT_MS);
        while let Some(field) = map.next_key::<&str>()? {
            match field {
                "id" => {
                    let text: &str = map.next_value()?;
                    id = Some(Id::try_from(text).map_err(|_| ctx.fail(SendError::IdTooLong))?);
                }
                "keys" => keys = Some(map.next_value_seed(KeysSeed(ctx))?),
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
        // The keys own their slots from now on.
        ctx.taken.clear();
        Ok(SendJob { id, keys, key_delay_ms })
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
                "intro" => intro = Some(map.next_value_seed(FrameSeed(ctx, Part::Intro))?),
                "repeat" => repeat = Some(map.next_value_seed(FrameSeed(ctx, Part::Repeat))?),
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

/// Why filling a frame stopped: the JSON, or a duration out of the limits.
enum Stop<E> {
    Json(E),
    Raw(RawError),
}

impl<'de> Visitor<'de> for FrameSeed<'_, '_> {
    type Value = Slot;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a list of durations in microseconds")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Slot, A::Error> {
        let FrameSeed(ctx, part) = self;
        let filled = ctx.pool.fill(part, |filler| {
            while let Some(us) = seq.next_element::<u32>().map_err(Stop::Json)? {
                filler.push(us).map_err(Stop::Raw)?;
            }
            Ok(())
        });
        let slot = filled.map_err(|stop| match stop {
            Filled::Full => ctx.fail(SendError::PoolFull),
            Filled::Raw(e) | Filled::Source(Stop::Raw(e)) => ctx.fail_key(KeyError::Raw(e)),
            Filled::Source(Stop::Json(e)) => e,
        })?;
        // A slot is at most RAW_SLOTS entries in, so `taken` always has room.
        let _ = ctx.taken.push(slot.index());
        Ok(slot)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::key::RawKey;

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
        assert_eq!(pool.free_slots(), RAW_SLOTS, "{body}");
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
        assert_eq!(pool.free_slots(), RAW_SLOTS - 3);
        let Source::Raw(RawKey { carrier_hz, intro, repeat: Some(repeat), min_repeats }) =
            &job.keys.front().unwrap().source
        else {
            panic!()
        };
        assert_eq!((*carrier_hz, *min_repeats), (38_000, 1));
        assert_eq!((pool.frame(intro).durations(), pool.frame(intro).gap_us()), (&[9000, 4500, 560][..], 40_000));
        assert_eq!(pool.frame(repeat).gap_us(), 96_000);
        assert_eq!(job.keys.iter().nth(2).unwrap().hold_ms, 300);
        release(job, &mut pool);
        assert_eq!(pool.free_slots(), RAW_SLOTS);
    }

    #[test]
    fn refusals_name_the_problem() {
        let key = |index, error| SendError::Key { index, error };
        assert!(matches!(refused(r#"{"keys":[{"code":"nec1:4:8"}"#), SendError::Json(_)));
        assert!(matches!(refused(r#"{"keys":[{"code":8}]}"#), SendError::Json(_)));
        assert!(matches!(refused(r#"{"keys":[{"code":"nec1:4:8"}]} x"#), SendError::Json(_)));
        assert_eq!(refused(r#"{"keys":[]}"#), SendError::NoKeys);
        assert_eq!(refused(r#"{"id":"x"}"#), SendError::NoKeys);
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
    fn a_full_pool_is_a_busy_refusal_and_keeps_nothing() {
        let frame = r#"{"raw":{"carrierHz":38000,"intro":[560,40000],"repeat":[560,40000]}}"#;
        let mut pool = RawPool::new();
        let half = format!(r#"{{"keys":[{}]}}"#, [frame; RAW_SLOTS / 4].join(","));
        let held = (parse_send(half.as_bytes(), &mut pool).unwrap(), parse_send(half.as_bytes(), &mut pool).unwrap());
        assert_eq!(pool.free_slots(), 0);
        let error = parse_send(format!(r#"{{"keys":[{frame}]}}"#).as_bytes(), &mut pool).unwrap_err();
        assert!(error.is_busy());
        release(held.0, &mut pool);
        assert_eq!(pool.free_slots(), RAW_SLOTS / 2);
        // A request that runs out halfway gives back what it took.
        let too_big = format!(r#"{{"keys":[{}]}}"#, [frame; RAW_SLOTS / 4 + 1].join(","));
        assert_eq!(parse_send(too_big.as_bytes(), &mut pool), Err(SendError::PoolFull));
        assert_eq!(pool.free_slots(), RAW_SLOTS / 2);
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
