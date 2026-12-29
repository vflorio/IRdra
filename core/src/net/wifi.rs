//! The Wi-Fi network the board joins: its name and password as typed on the console, and how long to
//! wait before trying it again.

use core::fmt;

/// Longest network name and password, from 802.11 and WPA2.
pub const SSID_MAX: usize = 32;
pub const PASSWORD_MAX: usize = 63;
/// Shortest WPA2 password.
pub const PASSWORD_MIN: usize = 8;

/// A WPA2 network. Its password is only for the radio and the flash: neither `Debug` nor `Display`
/// shows it.
#[derive(Clone, PartialEq, Eq)]
pub struct WifiNetwork {
    ssid: heapless::String<SSID_MAX>,
    password: heapless::String<PASSWORD_MAX>,
}

/// Why a name and a password cannot be those of a network.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WifiNetworkError {
    /// Not two words, or a quote that does not close.
    Syntax,
    /// The name is empty or over [`SSID_MAX`].
    Ssid,
    /// The password is not within [`PASSWORD_MIN`] and [`PASSWORD_MAX`].
    Password,
    /// A control character.
    Character,
}

impl fmt::Display for WifiNetworkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Syntax => f.write_str(
                "expected the network's name and its password, in double quotes if they have spaces \
                (then \\\" is a quote and \\\\ a backslash)",
            ),
            Self::Ssid => write!(f, "a network's name has 1 to {SSID_MAX} bytes"),
            Self::Password => write!(f, "a WPA2 password has {PASSWORD_MIN} to {PASSWORD_MAX} characters"),
            Self::Character => f.write_str("no control characters in a network's name or password"),
        }
    }
}

impl WifiNetwork {
    pub fn new(ssid: &str, password: &str) -> Result<Self, WifiNetworkError> {
        let ssid = heapless::String::try_from(ssid).ok().filter(|ssid| !ssid.is_empty());
        let password = heapless::String::try_from(password).ok().filter(|password| password.len() >= PASSWORD_MIN);
        let network =
            Self { ssid: ssid.ok_or(WifiNetworkError::Ssid)?, password: password.ok_or(WifiNetworkError::Password)? };
        if network.ssid.chars().chain(network.password.chars()).any(char::is_control) {
            return Err(WifiNetworkError::Character);
        }
        Ok(network)
    }

    /// Parses `<name> <password>`, each in double quotes if it has spaces.
    pub fn parse(words: &str) -> Result<Self, WifiNetworkError> {
        let (ssid, rest) = word::<SSID_MAX>(words, WifiNetworkError::Ssid)?;
        let (password, rest) = word::<PASSWORD_MAX>(rest, WifiNetworkError::Password)?;
        if !rest.trim_start().is_empty() {
            return Err(WifiNetworkError::Syntax);
        }
        Self::new(&ssid, &password)
    }

    pub fn ssid(&self) -> &str {
        &self.ssid
    }

    pub fn password(&self) -> &str {
        &self.password
    }
}

impl fmt::Debug for WifiNetwork {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "WifiNetwork({self})")
    }
}

/// The name alone, quoted as the console takes it.
impl fmt::Display for WifiNetwork {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.ssid())
    }
}

/// The first word of `text`, without its quotes, and what follows it. Over `N` bytes it is
/// `too_long`.
fn word<const N: usize>(
    text: &str,
    too_long: WifiNetworkError,
) -> Result<(heapless::String<N>, &str), WifiNetworkError> {
    let text = text.trim_start();
    let mut word = heapless::String::new();
    let Some(quoted) = text.strip_prefix('"') else {
        let (plain, rest) = text.split_at(text.find(char::is_whitespace).unwrap_or(text.len()));
        if plain.is_empty() {
            return Err(WifiNetworkError::Syntax);
        }
        word.push_str(plain).map_err(|_| too_long)?;
        return Ok((word, rest));
    };
    let mut chars = quoted.chars();
    loop {
        let c = match chars.next().ok_or(WifiNetworkError::Syntax)? {
            '"' => break,
            '\\' => chars.next().filter(|c| matches!(c, '"' | '\\')).ok_or(WifiNetworkError::Syntax)?,
            c => c,
        };
        word.push(c).map_err(|_| too_long)?;
    }
    let rest = chars.as_str();
    if rest.starts_with(|c: char| !c.is_whitespace()) {
        return Err(WifiNetworkError::Syntax);
    }
    Ok((word, rest))
}

/// How long to wait before the next attempt to join: longer each time, so that a network that is
/// gone is not hammered, and never so long that one that is back waits for the board.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Backoff {
    failures: u32,
}

impl Backoff {
    pub const MAX_S: u32 = 10;

    /// Seconds to wait now: 1, 2, 4, 8, then [`Self::MAX_S`].
    pub fn next_s(&mut self) -> u32 {
        let wait = 1u32.checked_shl(self.failures).map_or(Self::MAX_S, |s| s.min(Self::MAX_S));
        self.failures = self.failures.saturating_add(1);
        wait
    }

    /// The network was joined: start over.
    pub fn reset(&mut self) {
        self.failures = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(words: &str) -> Result<(String, String), WifiNetworkError> {
        WifiNetwork::parse(words).map(|n| (n.ssid().to_owned(), n.password().to_owned()))
    }

    #[test]
    fn words_and_quotes() {
        let is = |ssid: &str, password: &str| Ok((ssid.to_owned(), password.to_owned()));
        assert_eq!(parsed("lab secret-1"), is("lab", "secret-1"));
        assert_eq!(parsed("  lab   secret-1  "), is("lab", "secret-1"));
        assert_eq!(parsed(r#""My lab" "a b c d e""#), is("My lab", "a b c d e"));
        assert_eq!(parsed(r#""a \"b\" \\" secret-1"#), is(r#"a "b" \"#, "secret-1"));
        assert_eq!(
            parsed(r#"lab se"cr\et"#),
            is("lab", r#"se"cr\et"#),
            "only a word that starts with a quote is quoted"
        );
    }

    #[test]
    fn bad_words() {
        use WifiNetworkError::*;
        for (words, error) in [
            ("", Syntax),
            ("lab", Syntax),
            ("lab secret-1 more", Syntax),
            (r#""my lab secret-1"#, Syntax),
            (r#""my lab"secret-1"#, Syntax),
            (r#""my \lab" secret-1"#, Syntax),
            (r#""" secret-1"#, Ssid),
            ("lab seven77", Password),
            (r#"lab """#, Password),
            ("lab \"tab\there-\"", Character),
        ] {
            assert_eq!(parsed(words), Err(error), "{words}");
        }
        let long = |ssid: usize, password: usize| parsed(&format!("{} {}", "n".repeat(ssid), "p".repeat(password)));
        assert!(long(SSID_MAX, PASSWORD_MAX).is_ok());
        assert_eq!(long(SSID_MAX + 1, PASSWORD_MAX), Err(Ssid));
        assert_eq!(long(SSID_MAX, PASSWORD_MAX + 1), Err(Password));
    }

    #[test]
    fn the_password_is_never_formatted() {
        let network = WifiNetwork::new("my \"lab\"", "secret-1").unwrap();
        assert_eq!(network.to_string(), r#""my \"lab\"""#);
        assert!(!format!("{network} {network:?} {:?}", Some(&network)).contains("secret"));
    }

    #[test]
    fn backoff_grows_to_its_limit_and_starts_over() {
        let mut backoff = Backoff::default();
        let waits: Vec<u32> = (0..40).map(|_| backoff.next_s()).collect();
        assert_eq!(waits[..6], [1, 2, 4, 8, 10, 10]);
        assert!(waits[6..].iter().all(|&s| s == Backoff::MAX_S));
        backoff.reset();
        assert_eq!(backoff.next_s(), 1);
    }
}
