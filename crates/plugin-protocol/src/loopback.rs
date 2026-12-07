//! One-launch bootstrap and role-bound mutual proof for managed ingress.
//! The random key appears only on the child's startup pipe, never on TCP.
use ring::{
    hmac,
    rand::{SecureRandom, SystemRandom},
};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::DeserializeOwned};
use std::{fmt, io};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt};
use uuid::Uuid;
use zeroize::Zeroize;

pub const ENV: &str = "PA_INGRESS_TRANSPORT";
pub const MODE: &str = "loopback";
pub const MAX_LINE_BYTES: usize = 512; // includes one mandatory LF

pub struct Secret([u8; 32]);

impl Secret {
    pub fn random() -> Result<Self, ring::error::Unspecified> {
        let mut key = Self([0; 32]);
        SystemRandom::new().fill(&mut key.0)?;
        Ok(key)
    }
}
impl Drop for Secret {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}
impl Serialize for Secret {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut text = zeroize::Zeroizing::new([0u8; 64]);
        for (output, byte) in text
            .as_chunks_mut::<2>()
            .0
            .iter_mut()
            .zip(self.0.iter().copied())
        {
            output[0] = HEX[(byte >> 4) as usize];
            output[1] = HEX[(byte & 15) as usize];
        }
        serializer.serialize_str(std::str::from_utf8(&*text).map_err(serde::ser::Error::custom)?)
    }
}
impl<'de> Deserialize<'de> for Secret {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Hex;
        impl serde::de::Visitor<'_> for Hex {
            type Value = Secret;
            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a fixed-length lowercase hexadecimal value")
            }
            fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<Secret, E> {
                let digit = |c| match c {
                    b'0'..=b'9' => Ok(c - b'0'),
                    b'a'..=b'f' => Ok(c - b'a' + 10),
                    _ => Err(E::custom("invalid hexadecimal value")),
                };
                if text.len() != 64 {
                    return Err(E::custom("invalid hexadecimal length"));
                }
                let mut out = Secret([0; 32]);
                for (output, bytes) in out.0.iter_mut().zip(text.as_bytes().as_chunks::<2>().0) {
                    *output = digit(bytes[0])? * 16 + digit(bytes[1])?;
                }
                Ok(out)
            }
        }
        deserializer.deserialize_str(Hex)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Bootstrap {
    pub port: u16,
    pub instance: Uuid,
    pub nonce: Secret,
}
impl Bootstrap {
    pub fn valid(&self) -> bool {
        self.port != 0 && !self.instance.is_nil()
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientHello {
    pub instance: Uuid,
    pub challenge: Secret,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostProof {
    pub challenge: Secret,
    pub proof: Secret,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientProof {
    pub proof: Secret,
}

fn proof_message(tag: u8, hello: &ClientHello, challenge: &Secret) -> [u8; 81] {
    // Fixed-size concatenation; 1=host, 2=plugin. Bind the instance in
    // addition to the two fresh challenges (no reflection or replay).
    let mut msg = [0; 81];
    msg[0] = tag;
    msg[1..17].copy_from_slice(hello.instance.as_bytes());
    msg[17..49].copy_from_slice(&hello.challenge.0);
    msg[49..81].copy_from_slice(&challenge.0);
    msg
}
fn prove(tag: u8, key: &Secret, hello: &ClientHello, challenge: &Secret) -> Secret {
    let key = hmac::Key::new(hmac::HMAC_SHA256, &key.0);
    let signed = hmac::sign(&key, &proof_message(tag, hello, challenge));
    let mut proof = [0; 32];
    proof.copy_from_slice(signed.as_ref());
    Secret(proof)
}
fn verify(tag: u8, key: &Secret, hello: &ClientHello, challenge: &Secret, proof: &Secret) -> bool {
    let key = hmac::Key::new(hmac::HMAC_SHA256, &key.0);
    hmac::verify(&key, &proof_message(tag, hello, challenge), &proof.0).is_ok()
}
pub fn host_proof(key: &Secret, hello: &ClientHello, challenge: &Secret) -> Secret {
    prove(1, key, hello, challenge)
}
pub fn client_proof(key: &Secret, hello: &ClientHello, challenge: &Secret) -> Secret {
    prove(2, key, hello, challenge)
}
pub fn verify_host(key: &Secret, hello: &ClientHello, challenge: &Secret, proof: &Secret) -> bool {
    verify(1, key, hello, challenge, proof)
}
pub fn verify_client(
    key: &Secret,
    hello: &ClientHello,
    challenge: &Secret,
    proof: &Secret,
) -> bool {
    verify(2, key, hello, challenge, proof)
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid loopback handshake frame",
    )
}
pub fn encode_line<T: Serialize>(value: &T) -> io::Result<Vec<u8>> {
    let mut line = serde_json::to_vec(value).map_err(|_| invalid())?;
    if line.len() >= MAX_LINE_BYTES {
        line.zeroize();
        return Err(invalid());
    }
    line.push(b'\n');
    Ok(line)
}
pub fn decode_line<T: DeserializeOwned>(line: &[u8]) -> io::Result<T> {
    if line.len() > MAX_LINE_BYTES
        || line.last() != Some(&b'\n')
        || line[..line.len() - 1].contains(&b'\n')
    {
        return Err(invalid());
    }
    // Serde struct visitors also accept positional sequences. Authentication
    // records have one object shape, not equivalent positional alternatives.
    if line.iter().find(|byte| !byte.is_ascii_whitespace()) != Some(&b'{') {
        return Err(invalid());
    }
    serde_json::from_slice(&line[..line.len() - 1]).map_err(|_| invalid())
}
pub async fn read_line<R: AsyncBufRead + Unpin>(reader: &mut R) -> io::Result<Vec<u8>> {
    let mut line = Vec::new();
    reader
        .take(MAX_LINE_BYTES as u64)
        .read_until(b'\n', &mut line)
        .await?;
    if line.last() != Some(&b'\n') {
        return Err(invalid());
    }
    Ok(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proof_is_instance_role_and_challenge_bound() {
        let key = Secret([3; 32]);
        let mut hello = ClientHello {
            instance: Uuid::from_u128(1),
            challenge: Secret([4; 32]),
        };
        let challenge = Secret([6; 32]);
        let proof = host_proof(&key, &hello, &challenge);
        assert!(verify_host(&key, &hello, &challenge, &proof));
        assert!(!verify_client(&key, &hello, &challenge, &proof));
        assert!(!verify_host(&key, &hello, &Secret([7; 32]), &proof));
        assert!(!verify_host(&Secret([9; 32]), &hello, &challenge, &proof));
        hello.instance = Uuid::from_u128(2);
        assert!(!verify_host(&key, &hello, &challenge, &proof));
    }

    #[test]
    fn frame_has_fixed_limit_and_requires_lf_and_known_fields() {
        let key = Secret([4; 32]);
        let encoded = encode_line(&ClientProof { proof: key }).unwrap();
        assert!(decode_line::<ClientProof>(&encoded).is_ok());
        let proof_object = std::str::from_utf8(&encoded).unwrap();
        let proof = proof_object
            .trim()
            .strip_prefix(r#"{"proof":"#)
            .unwrap()
            .trim_end_matches('}');
        assert!(decode_line::<ClientProof>(format!("[{proof}]\n").as_bytes()).is_err());
        assert!(
            decode_line::<ClientProof>(
                format!("{{\"proof\":{proof},\"proof\":{proof}}}\n").as_bytes()
            )
            .is_err()
        );
        assert!(decode_line::<ClientProof>(&encoded[..encoded.len() - 1]).is_err());
        let mut at_limit = encoded[..encoded.len() - 1].to_vec();
        at_limit.resize(MAX_LINE_BYTES - 1, b' ');
        at_limit.push(b'\n');
        assert!(decode_line::<ClientProof>(&at_limit).is_ok());
        at_limit.insert(0, b' ');
        assert!(decode_line::<ClientProof>(&at_limit).is_err());
        let proof = std::str::from_utf8(&encoded).unwrap().trim();
        assert!(
            decode_line::<ClientProof>(
                format!("{},\"extra\":1}}\n", proof.trim_end_matches('}')).as_bytes()
            )
            .is_err()
        );
    }
}
