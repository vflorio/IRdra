//! Multicast DNS: the board found by name, without a DNS server or a DHCP reservation.
//!
//! The board answers for `<hostname>.local` (RFC 6762) and announces one service, `_irdra._tcp`
//! (DNS-SD, RFC 6763), so hosts can list the boards of a network:
//!
//! - `_services._dns-sd._udp.local` PTR `_irdra._tcp.local`
//! - `_irdra._tcp.local` PTR `<hostname>._irdra._tcp.local`
//! - `<hostname>._irdra._tcp.local` SRV `<hostname>.local`, port 80, and TXT `version=…`
//! - `<hostname>.local` A, and NSEC to say that there is no other address, so that a host asking
//!   for an IPv6 one does not wait for it
//!
//! Left out: probing for conflicts, since the default hostname comes from the MAC (two boards given
//! the same name by hand would both answer), and name compression, since every packet is small.

use core::net::Ipv4Addr;

use crate::text::SliceWriter;

pub const PORT: u16 = 5353;
pub const GROUP: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);

/// Room for the largest packet the board sends: every record, with the longest hostname and version.
pub const PACKET_MAX: usize = 768;

const HEADER_LEN: usize = 12;

const TYPE_A: u16 = 1;
const TYPE_PTR: u16 = 12;
const TYPE_TXT: u16 = 16;
const TYPE_SRV: u16 = 33;
const TYPE_NSEC: u16 = 47;
const TYPE_ANY: u16 = 255;
const CLASS_IN: u16 = 1;
const CLASS_ANY: u16 = 255;
/// In a question, "answer by unicast if you like"; in an answer, "this replaces what you knew".
const TOP_BIT: u16 = 0x8000;

/// How long hosts may keep a record that depends on the address or the hostname, and the others.
const TTL_HOST_S: u32 = 120;
const TTL_OTHER_S: u32 = 4_500;
/// The limit for a plain DNS client, which will not hear of changes.
const TTL_LEGACY_S: u32 = 10;

/// What the board says of itself.
#[derive(Clone, Copy, Debug)]
pub struct Host<'a> {
    pub hostname: &'a str,
    pub address: Ipv4Addr,
    pub http_port: u16,
    pub version: &'a str,
}

/// A packet to send in answer to a query, in the first `len` bytes of the output buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Answer {
    pub len: usize,
    /// Other boards answer the same question: wait a random 20 to 120 ms first, so that the
    /// packets do not all collide.
    pub shared: bool,
}

/// The names the board answers for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Name {
    Services,
    Service,
    Instance,
    Host,
}

impl Name {
    const ALL: [Self; 4] = [Self::Services, Self::Service, Self::Instance, Self::Host];

    /// Its labels, the empty ones aside.
    fn labels(self, hostname: &str) -> impl Iterator<Item = &str> {
        let labels = match self {
            Self::Services => ["_services", "_dns-sd", "_udp", "local"],
            Self::Service => ["_irdra", "_tcp", "local", ""],
            Self::Instance => [hostname, "_irdra", "_tcp", "local"],
            Self::Host => [hostname, "local", "", ""],
        };
        labels.into_iter().filter(|label| !label.is_empty())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Record {
    ServicesPtr,
    ServicePtr,
    Srv,
    Txt,
    A,
    Nsec,
}

impl Record {
    const ALL: [Self; 6] = [Self::ServicesPtr, Self::ServicePtr, Self::Srv, Self::Txt, Self::A, Self::Nsec];

    fn name(self) -> Name {
        match self {
            Self::ServicesPtr => Name::Services,
            Self::ServicePtr => Name::Service,
            Self::Srv | Self::Txt => Name::Instance,
            Self::A | Self::Nsec => Name::Host,
        }
    }

    fn kind(self) -> u16 {
        match self {
            Self::ServicesPtr | Self::ServicePtr => TYPE_PTR,
            Self::Srv => TYPE_SRV,
            Self::Txt => TYPE_TXT,
            Self::A => TYPE_A,
            Self::Nsec => TYPE_NSEC,
        }
    }

    /// Other boards have records of the same name and type.
    fn is_shared(self) -> bool {
        self.kind() == TYPE_PTR
    }

    fn ttl_s(self) -> u32 {
        match self {
            Self::Srv | Self::A | Self::Nsec => TTL_HOST_S,
            Self::ServicesPtr | Self::ServicePtr | Self::Txt => TTL_OTHER_S,
        }
    }

    /// What whoever asks for this record will ask for next.
    fn additional(self) -> Records {
        match self {
            Self::ServicesPtr | Self::Nsec => Records::NONE,
            Self::ServicePtr => Records::NONE.with(Self::Srv).with(Self::Txt).with(Self::A).with(Self::Nsec),
            Self::Srv | Self::Txt => Records::NONE.with(Self::A).with(Self::Nsec),
            Self::A => Records::NONE.with(Self::Nsec),
        }
    }
}

/// A set of records.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Records(u8);

impl Records {
    const NONE: Self = Self(0);

    fn with(self, record: Record) -> Self {
        Self(self.0 | 1 << record as u8)
    }

    fn without(self, others: Self) -> Self {
        Self(self.0 & !others.0)
    }

    fn and(self, others: Self) -> Self {
        Self(self.0 | others.0)
    }

    fn iter(self) -> impl Iterator<Item = Record> {
        Record::ALL.into_iter().filter(move |&record| self.0 & 1 << record as u8 != 0)
    }

    fn count(self) -> u16 {
        self.0.count_ones() as u16
    }
}

/// Answers `packet`, received from a host's port `from_port`, if it asks for something of the
/// board's. Send the answer to [`GROUP`], or back to the host if its port is not [`PORT`]: then it
/// is a plain DNS client, which expects its question and its ID back.
pub fn answer(packet: &[u8], from_port: u16, host: &Host<'_>, out: &mut [u8]) -> Option<Answer> {
    let mut reader = Reader { packet, at: 0 };
    let id = reader.u16()?;
    let flags = reader.u16()?;
    let [questions, known, _, _] = [reader.u16()?, reader.u16()?, reader.u16()?, reader.u16()?];
    // Only standard queries: QR and OPCODE zero.
    if flags & 0xf800 != 0 {
        return None;
    }
    let mut wanted = Records::NONE;
    for _ in 0..questions {
        wanted = wanted.and(reader.question(host)?);
    }
    let asked = &packet[HEADER_LEN..reader.at];
    let wanted = wanted.without(reader.known_answers(known, host));
    if wanted == Records::NONE {
        return None;
    }
    let reply_to = (from_port != PORT).then_some(Legacy { id, questions, asked });
    let len = write_packet(wanted, reply_to, host, out)?;
    Some(Answer { len, shared: wanted.iter().any(Record::is_shared) })
}

/// The unsolicited answer that tells the network the board is there, or has a new address; returns
/// its length.
pub fn announcement(host: &Host<'_>, out: &mut [u8]) -> Option<usize> {
    write_packet(Record::ALL.into_iter().fold(Records::NONE, Records::with), None, host, out)
}

/// What a plain DNS client gets back of its query.
#[derive(Clone, Copy)]
struct Legacy<'a> {
    id: u16,
    questions: u16,
    asked: &'a [u8],
}

struct Reader<'a> {
    packet: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let taken = self.packet.get(self.at..self.at.checked_add(n)?)?;
        self.at += n;
        Some(taken)
    }

    fn u16(&mut self) -> Option<u16> {
        self.take(2).map(|b| u16::from_be_bytes([b[0], b[1]]))
    }

    fn u32(&mut self) -> Option<u32> {
        self.take(4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    /// Reads a name and recognises it if it is one of the board's.
    fn name(&mut self, host: &Host<'_>) -> Option<Option<Name>> {
        let start = self.at;
        loop {
            match self.take(1)?[0] {
                0 => break,
                len @ 1..=63 => {
                    self.take(len.into())?;
                }
                0xc0.. => {
                    self.take(1)?;
                    break;
                }
                _ => return None,
            }
        }
        Some(Name::ALL.into_iter().find(|name| is_name(self.packet, start, name.labels(host.hostname))))
    }

    /// Reads a question; returns the records that answer it.
    fn question(&mut self, host: &Host<'_>) -> Option<Records> {
        let name = self.name(host)?;
        let kind = self.u16()?;
        let class = self.u16()? & !TOP_BIT;
        let Some(name) = name.filter(|_| class == CLASS_IN || class == CLASS_ANY) else { return Some(Records::NONE) };
        let matching = |record: &Record| record.name() == name && (kind == TYPE_ANY || kind == record.kind());
        let records = Record::ALL.into_iter().filter(matching).fold(Records::NONE, Records::with);
        // An address of another family: say that there is none.
        let none_such = records == Records::NONE && name == Name::Host;
        Some(if none_such { records.with(Record::Nsec) } else { records })
    }

    /// The answers the host already has, which need not be repeated. Only the shared records are
    /// looked for: those are the ones hosts ask for again and again.
    fn known_answers(&mut self, count: u16, host: &Host<'_>) -> Records {
        let mut known = Records::NONE;
        for _ in 0..count {
            match self.known_answer(host) {
                Some(Some(record)) => known = known.with(record),
                Some(None) => {}
                None => break,
            }
        }
        known
    }

    fn known_answer(&mut self, host: &Host<'_>) -> Option<Option<Record>> {
        let name = self.name(host)?;
        let kind = self.u16()?;
        let _class = self.u16()?;
        let ttl_s = self.u32()?;
        let len = self.u16()?;
        let data_at = self.at;
        self.take(len.into())?;
        let (record, target) = match name {
            Some(Name::Services) => (Record::ServicesPtr, Name::Service),
            Some(Name::Service) => (Record::ServicePtr, Name::Instance),
            _ => return Some(None),
        };
        // Known for long enough: at least half of its life is left.
        let is_known = kind == TYPE_PTR
            && ttl_s >= record.ttl_s() / 2
            && is_name(self.packet, data_at, target.labels(host.hostname));
        Some(is_known.then_some(record))
    }
}

/// Whether the name at `at` in `packet`, compressed or not, is made of `labels`.
fn is_name<'l>(packet: &[u8], mut at: usize, mut labels: impl Iterator<Item = &'l str>) -> bool {
    loop {
        match packet.get(at).copied() {
            Some(0) => return labels.next().is_none(),
            Some(len @ 1..=63) => {
                let label = packet.get(at + 1..at + 1 + usize::from(len));
                let Some((label, expected)) = label.zip(labels.next()) else { return false };
                if !label.eq_ignore_ascii_case(expected.as_bytes()) {
                    return false;
                }
                at += 1 + label.len();
            }
            Some(high @ 0xc0..) => {
                let Some(&low) = packet.get(at + 1) else { return false };
                let target = usize::from(high & 0x3f) << 8 | usize::from(low);
                // Pointers only go back, so this ends.
                if target >= at {
                    return false;
                }
                at = target;
            }
            _ => return false,
        }
    }
}

fn write_packet(answers: Records, legacy: Option<Legacy<'_>>, host: &Host<'_>, out: &mut [u8]) -> Option<usize> {
    let additional = answers.iter().fold(Records::NONE, |set, record| set.and(record.additional())).without(answers);
    let mut w = Writer { out: SliceWriter::new(out), host, legacy: legacy.is_some() };
    let Legacy { id, questions, asked } = legacy.unwrap_or(Legacy { id: 0, questions: 0, asked: &[] });
    // A response, authoritative.
    [id, 0x8400, questions, answers.count(), 0, additional.count()].into_iter().try_for_each(|n| w.u16(n))?;
    w.bytes(asked)?;
    answers.iter().chain(additional.iter()).try_for_each(|record| w.record(record))?;
    Some(w.out.len())
}

struct Writer<'a> {
    out: SliceWriter<'a>,
    host: &'a Host<'a>,
    legacy: bool,
}

impl Writer<'_> {
    fn bytes(&mut self, bytes: &[u8]) -> Option<()> {
        self.out.write_bytes(bytes).ok()
    }

    fn u16(&mut self, n: u16) -> Option<()> {
        self.bytes(&n.to_be_bytes())
    }

    /// A string after its length, at most 255 bytes.
    fn string(&mut self, parts: &[&str]) -> Option<()> {
        let len = parts.iter().map(|part| part.len()).sum::<usize>();
        self.bytes(&[u8::try_from(len).ok()?])?;
        parts.iter().try_for_each(|part| self.bytes(part.as_bytes()))
    }

    fn name(&mut self, name: Name) -> Option<()> {
        name.labels(self.host.hostname).try_for_each(|label| self.string(&[label]))?;
        self.bytes(&[0])
    }

    fn name_len(&self, name: Name) -> usize {
        name.labels(self.host.hostname).map(|label| 1 + label.len()).sum::<usize>() + 1
    }

    fn record(&mut self, record: Record) -> Option<()> {
        let replaces = !record.is_shared() && !self.legacy;
        let ttl_s = if self.legacy { record.ttl_s().min(TTL_LEGACY_S) } else { record.ttl_s() };
        self.name(record.name())?;
        self.u16(record.kind())?;
        self.u16(CLASS_IN | if replaces { TOP_BIT } else { 0 })?;
        self.bytes(&ttl_s.to_be_bytes())?;
        match record {
            Record::ServicesPtr => self.pointer(Name::Service),
            Record::ServicePtr => self.pointer(Name::Instance),
            Record::Srv => {
                self.data_len(6 + self.name_len(Name::Host))?;
                // Priority, weight, port.
                [0, 0, self.host.http_port].into_iter().try_for_each(|n| self.u16(n))?;
                self.name(Name::Host)
            }
            Record::Txt => {
                let version = ["version=", self.host.version];
                self.data_len(1 + version[0].len() + version[1].len())?;
                self.string(&version)
            }
            Record::A => {
                self.data_len(4)?;
                self.bytes(&self.host.address.octets())
            }
            Record::Nsec => {
                // The types that exist: in window 0, one byte of bitmap, with the bit of type 1, A.
                self.data_len(self.name_len(Name::Host) + 3)?;
                self.name(Name::Host)?;
                self.bytes(&[0, 1, 0x40])
            }
        }
    }

    fn pointer(&mut self, target: Name) -> Option<()> {
        self.data_len(self.name_len(target))?;
        self.name(target)
    }

    fn data_len(&mut self, len: usize) -> Option<()> {
        self.u16(u16::try_from(len).ok()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOST: Host<'_> = Host {
        hostname: "irdra-123459",
        address: Ipv4Addr::new(192, 168, 1, 50),
        http_port: 80,
        version: "0.1.0+b64f177",
    };

    fn dns_name(name: &str) -> Vec<u8> {
        let mut bytes: Vec<u8> = name.split('.').flat_map(|l| [&[l.len() as u8], l.as_bytes()].concat()).collect();
        bytes.push(0);
        bytes
    }

    fn header(id: u16, flags: u16, questions: u16, answers: u16) -> Vec<u8> {
        [id, flags, questions, answers, 0, 0].iter().flat_map(|n| n.to_be_bytes()).collect()
    }

    fn query(name: &str, kind: u16) -> Vec<u8> {
        [header(0, 0, 1, 0), dns_name(name), kind.to_be_bytes().to_vec(), vec![0, 1]].concat()
    }

    /// A record as text: name, type, class, TTL and data.
    type Seen = (String, u16, u16, u32, Vec<u8>);

    fn read_name(packet: &[u8], at: &mut usize) -> String {
        let mut labels = Vec::new();
        while packet[*at] != 0 {
            let len = usize::from(packet[*at]);
            labels.push(String::from_utf8(packet[*at + 1..*at + 1 + len].to_vec()).unwrap());
            *at += 1 + len;
        }
        *at += 1;
        labels.join(".")
    }

    /// The header and the records of a packet without questions, which must end where they do.
    fn read(packet: &[u8]) -> ([u16; 6], Vec<Seen>) {
        let n16 = |at: usize| u16::from_be_bytes([packet[at], packet[at + 1]]);
        let header: [u16; 6] = core::array::from_fn(|i| n16(2 * i));
        assert_eq!(header[2], 0);
        let mut at = HEADER_LEN;
        let records = (0..header[3] + header[5])
            .map(|_| {
                let name = read_name(packet, &mut at);
                let ttl = u32::from_be_bytes(packet[at + 4..at + 8].try_into().unwrap());
                let data = at + 10..at + 10 + usize::from(n16(at + 8));
                let seen = (name, n16(at), n16(at + 2), ttl, packet[data.clone()].to_vec());
                at = data.end;
                seen
            })
            .collect();
        assert_eq!(at, packet.len());
        (header, records)
    }

    fn ask(packet: &[u8]) -> Option<(Answer, [u16; 6], Vec<Seen>)> {
        let mut out = [0; PACKET_MAX];
        let answer = answer(packet, PORT, &HOST, &mut out)?;
        let (header, records) = read(&out[..answer.len]);
        Some((answer, header, records))
    }

    fn kinds(records: &[Seen]) -> Vec<u16> {
        records.iter().map(|r| r.1).collect()
    }

    #[test]
    fn the_address_of_the_host() {
        let (answer, header, records) = ask(&query("IRdra-123459.LOCAL", TYPE_A)).unwrap();
        assert!(!answer.shared);
        assert_eq!(header, [0, 0x8400, 0, 1, 0, 1]);
        let name = "irdra-123459.local".to_owned();
        assert_eq!(records[0], (name.clone(), TYPE_A, 0x8001, 120, vec![192, 168, 1, 50]));
        assert_eq!(records[1], (name.clone(), TYPE_NSEC, 0x8001, 120, [dns_name(&name), vec![0, 1, 0x40]].concat()));
    }

    #[test]
    fn no_ipv6_address_is_said_at_once() {
        let (_, header, records) = ask(&query("irdra-123459.local", 28)).unwrap();
        assert_eq!((header[3], header[5]), (1, 0));
        assert_eq!(kinds(&records), [TYPE_NSEC]);
    }

    #[test]
    fn the_service_comes_with_all_it_takes_to_use_it() {
        let (answer, header, records) = ask(&query("_irdra._tcp.local", TYPE_PTR)).unwrap();
        assert!(answer.shared);
        assert_eq!((header[3], header[5]), (1, 4));
        assert_eq!(kinds(&records), [TYPE_PTR, TYPE_SRV, TYPE_TXT, TYPE_A, TYPE_NSEC]);
        let instance = "irdra-123459._irdra._tcp.local";
        assert_eq!(records[0], ("_irdra._tcp.local".to_owned(), TYPE_PTR, 1, 4_500, dns_name(instance)));
        assert_eq!(records[1].0, instance);
        assert_eq!(records[1].4, [vec![0, 0, 0, 0, 0, 80], dns_name("irdra-123459.local")].concat());
        assert_eq!(records[2].4, b"\x15version=0.1.0+b64f177");
    }

    #[test]
    fn the_kinds_of_service() {
        let (answer, _, records) = ask(&query("_services._dns-sd._udp.local", TYPE_PTR)).unwrap();
        assert!(answer.shared);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].4, dns_name("_irdra._tcp.local"));
    }

    #[test]
    fn any_gets_every_record_of_the_name() {
        let (_, header, records) = ask(&query("irdra-123459._irdra._tcp.local", TYPE_ANY)).unwrap();
        assert_eq!((header[3], header[5]), (2, 2));
        assert_eq!(kinds(&records), [TYPE_SRV, TYPE_TXT, TYPE_A, TYPE_NSEC]);
    }

    #[test]
    fn questions_for_others_get_no_answer() {
        for name in ["irdra-123450.local", "irdra-123459.lan", "x.irdra-123459.local", "local", "_http._tcp.local"] {
            assert_eq!(ask(&query(name, TYPE_ANY)), None, "{name}");
        }
        assert_eq!(ask(&query("_irdra._tcp.local", TYPE_A)), None);
        let mut other_class = query("irdra-123459.local", TYPE_A);
        *other_class.last_mut().unwrap() = 3;
        assert_eq!(ask(&other_class), None);
        let mut response = query("irdra-123459.local", TYPE_A);
        response[2] = 0x84;
        assert_eq!(ask(&response), None, "another board's answer is not a question");
    }

    #[test]
    fn several_questions_and_compressed_names() {
        // The second name is `_irdra` and a pointer to `_tcp.local` in the first.
        let first = dns_name("_http._tcp.local");
        let pointer = 0xc000 | (HEADER_LEN as u16 + 6);
        let packet = [
            header(0, 0, 2, 0),
            first,
            vec![0, 12, 0x80, 1],
            b"\x06_irdra".to_vec(),
            pointer.to_be_bytes().to_vec(),
            vec![0, 12, 0x80, 1],
        ]
        .concat();
        assert_eq!(kinds(&ask(&packet).unwrap().2)[0], TYPE_PTR);
    }

    #[test]
    fn an_answer_already_known_is_not_repeated() {
        let known = |instance: &str, ttl: u32| {
            let data = dns_name(instance);
            let mut packet = query("_irdra._tcp.local", TYPE_PTR);
            packet[7] = 1;
            // The name of the record points back to the question's.
            packet.extend([0xc0, 12, 0, 12, 0, 1]);
            packet.extend(ttl.to_be_bytes());
            packet.extend((data.len() as u16).to_be_bytes());
            packet.extend(data);
            packet
        };
        assert_eq!(ask(&known("irdra-123459._irdra._tcp.local", 4_000)), None);
        assert!(ask(&known("irdra-123459._irdra._tcp.local", 1_000)).is_some(), "about to expire");
        assert!(ask(&known("irdra-aaaaaa._irdra._tcp.local", 4_000)).is_some(), "another board's");
    }

    #[test]
    fn a_plain_dns_client_gets_its_question_back() {
        let mut packet = query("irdra-123459.local", TYPE_A);
        packet[..2].copy_from_slice(&[0xab, 0xcd]);
        let mut out = [0; PACKET_MAX];
        let Answer { len, .. } = answer(&packet, 40_000, &HOST, &mut out).unwrap();
        assert_eq!(out[..HEADER_LEN], [0xab, 0xcd, 0x84, 0, 0, 1, 0, 1, 0, 0, 0, 1]);
        assert_eq!(out[HEADER_LEN..packet.len()], packet[HEADER_LEN..]);
        let record = [dns_name("irdra-123459.local"), vec![0, 1, 0, 1, 0, 0, 0, 10, 0, 4, 192, 168, 1, 50]].concat();
        assert_eq!(out[packet.len()..packet.len() + record.len()], record);
        assert!(len > packet.len() + record.len());
    }

    #[test]
    fn malformed_packets_are_ignored() {
        let whole = query("irdra-123459.local", TYPE_A);
        for len in 0..whole.len() {
            assert_eq!(ask(&whole[..len]), None, "{len} bytes");
        }
        // A pointer to itself, one forward, and a reserved label type.
        for name in [[0xc0, 12], [0xc0, 40], [0x80, 0]] {
            let packet = [header(0, 0, 1, 0), name.to_vec(), vec![0, 1, 0, 1]].concat();
            assert_eq!(ask(&packet), None, "{name:?}");
        }
    }

    #[test]
    fn the_largest_packets_fit() {
        let hostname = "h".repeat(crate::net::HOSTNAME_MAX);
        let version = "0.1.0+0123456789abcdef0123456789abcdef01234567-dirty";
        let host = Host { hostname: &hostname, version, ..HOST };
        let mut out = [0; PACKET_MAX];
        let len = announcement(&host, &mut out).unwrap();
        assert_eq!(kinds(&read(&out[..len]).1), [TYPE_PTR, TYPE_PTR, TYPE_SRV, TYPE_TXT, TYPE_A, TYPE_NSEC]);
        assert_eq!(announcement(&host, &mut out[..len - 1]), None);
    }
}
