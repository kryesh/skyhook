use rmp_serde::decode::Error;
use serde::{Deserialize, Deserializer};

/// The one value `message` encodes: a message holds nothing after its value, so one
/// that does is refused.
pub fn decode<'a, T: Deserialize<'a>>(message: &'a [u8]) -> Result<T, Error> {
    let mut decoder = rmp_serde::Deserializer::from_read_ref(message);
    let value = T::deserialize(&mut decoder)?;
    // The decoder tells no position, but only one that has read every byte finds no
    // marker where another value would begin. An option is told from its marker alone,
    // so nothing a marker begins is read, whose end would be mistaken for the message's.
    match Option::<Unread>::deserialize(&mut decoder) {
        Err(Error::InvalidMarkerRead(error))
            if error.kind() == std::io::ErrorKind::UnexpectedEof =>
        {
            Ok(value)
        }
        _ => Err(Error::Syntax("bytes follow the message's value".to_owned())),
    }
}

/// What a marker begins, left unread.
struct Unread;

impl<'de> Deserialize<'de> for Unread {
    fn deserialize<D: Deserializer<'de>>(_: D) -> Result<Self, D::Error> {
        Ok(Self)
    }
}

#[cfg(test)]
mod tests {
    /// A message is one value: one followed by bytes of any kind is refused, the start
    /// of a value that the message ends within among them.
    #[test]
    fn trailing_bytes_are_refused() {
        let encoded = rmp_serde::to_vec(&("crossed", 7)).unwrap();
        assert_eq!(
            super::decode::<(&str, u8)>(&encoded).unwrap(),
            ("crossed", 7)
        );
        for trailing in [&[0xc0][..], &[0xc1], &[0xd9], &[0x91], &[0x81, 0], &encoded] {
            let longer = [&encoded[..], trailing].concat();
            assert!(
                super::decode::<(&str, u8)>(&longer).is_err(),
                "{trailing:?}"
            );
        }
    }
}
