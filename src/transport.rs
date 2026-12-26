//! Шифрованный канал поверх TCP и сопряжение по коду.
//!
//! Рукопожатие — Noise XX: стороны обмениваются постоянными ключами, дальше
//! весь трафик идёт под ChaCha20-Poly1305. При первом знакомстве код из шести
//! цифр проверяется по SPAKE2, привязанному к этому рукопожатию: посредник
//! в сети не может ни подслушать код, ни перебрать его офлайн — у него одна
//! попытка на соединение, а после нескольких неудач код меняется.

use std::io::{self, BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::Duration;

use blake2::{Blake2s256, Digest};
use serde::Serialize;
use serde::de::DeserializeOwned;
use snow::{Builder, HandshakeState, StatelessTransportState};
use spake2::{Ed25519Group, Identity as SpakeId, Password, Spake2};

use crate::config::to_hex;

const PATTERN: &str = "Noise_XX_25519_ChaChaPoly_BLAKE2s";
const PROLOGUE: &[u8] = b"kvm-share/2";
const TAG: usize = 16;
const MAX_RECORD: usize = 65535;
/// Полезных байт в записи: минус тег и байт-признак продолжения.
const MAX_FRAGMENT: usize = MAX_RECORD - TAG - 1;
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(6);

fn bad(e: impl ToString) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e.to_string())
}

/// Пара ключей этого ПК.
#[derive(Clone)]
pub struct Identity {
    pub private: Vec<u8>,
    pub public: Vec<u8>,
}

impl Identity {
    pub fn generate() -> io::Result<Self> {
        let pair = Builder::new(PATTERN.parse().map_err(bad)?).generate_keypair().map_err(bad)?;
        Ok(Self { private: pair.private, public: pair.public })
    }
    pub fn id(&self) -> String {
        to_hex(&self.public)
    }
}

pub struct SecureWriter {
    stream: TcpStream,
    noise: Arc<StatelessTransportState>,
    nonce: u64,
    out: Vec<u8>,
    plain: Vec<u8>,
}

impl SecureWriter {
    /// Зашифровать сообщение в буфер отправки.
    pub fn queue<T: Serialize>(&mut self, message: &T) -> io::Result<()> {
        let bytes = postcard::to_stdvec(message).map_err(bad)?;
        let mut rest = &bytes[..];
        loop {
            let (part, tail) = rest.split_at(rest.len().min(MAX_FRAGMENT));
            rest = tail;
            self.plain.clear();
            self.plain.push(!rest.is_empty() as u8);
            self.plain.extend_from_slice(part);
            let start = self.out.len();
            self.out.resize(start + 2 + self.plain.len() + TAG, 0);
            let n = self
                .noise
                .write_message(self.nonce, &self.plain, &mut self.out[start + 2..])
                .map_err(bad)?;
            self.nonce += 1;
            self.out[start..start + 2].copy_from_slice(&(n as u16).to_be_bytes());
            self.out.truncate(start + 2 + n);
            if rest.is_empty() {
                return Ok(());
            }
        }
    }

    pub fn flush(&mut self) -> io::Result<()> {
        let result = self.stream.write_all(&self.out);
        self.out.clear();
        self.out.shrink_to(1 << 20);
        result
    }

    pub fn send<T: Serialize>(&mut self, message: &T) -> io::Result<()> {
        self.queue(message)?;
        self.flush()
    }
}

pub struct SecureReader {
    stream: BufReader<TcpStream>,
    noise: Arc<StatelessTransportState>,
    nonce: u64,
    limit: usize,
    record: Vec<u8>,
    plain: Vec<u8>,
    message: Vec<u8>,
}

impl SecureReader {
    pub fn set_limit(&mut self, limit: usize) {
        self.limit = limit;
    }

    pub fn recv<T: DeserializeOwned>(&mut self) -> io::Result<T> {
        self.message.clear();
        self.message.shrink_to(1 << 20);
        loop {
            let mut head = [0u8; 2];
            self.stream.read_exact(&mut head)?;
            let len = u16::from_be_bytes(head) as usize;
            if len < TAG + 1 {
                return Err(bad("слишком короткая запись"));
            }
            self.record.resize(len, 0);
            self.stream.read_exact(&mut self.record)?;
            self.plain.resize(len, 0);
            let n = self.noise.read_message(self.nonce, &self.record, &mut self.plain).map_err(bad)?;
            self.nonce += 1;
            if n == 0 || self.message.len() + n > self.limit {
                return Err(bad("недопустимый размер сообщения"));
            }
            self.message.extend_from_slice(&self.plain[1..n]);
            if self.plain[0] == 0 {
                return postcard::from_bytes(&self.message).map_err(bad);
            }
        }
    }
}

/// Установленный канал. Собеседник пока лишь доказал владение своим ключом —
/// доверять ли этому ключу, решает вызывающий код.
pub struct Secure {
    pub reader: SecureReader,
    pub writer: SecureWriter,
    pub peer_key: String,
    hash: Vec<u8>,
    initiator: bool,
}

fn write_frame(stream: &mut TcpStream, data: &[u8]) -> io::Result<()> {
    let mut frame = (data.len() as u16).to_be_bytes().to_vec();
    frame.extend_from_slice(data);
    stream.write_all(&frame)
}

fn read_frame(stream: &mut TcpStream) -> io::Result<Vec<u8>> {
    let mut head = [0u8; 2];
    stream.read_exact(&mut head)?;
    let len = u16::from_be_bytes(head) as usize;
    if len > 1024 {
        return Err(bad("это не KVM Share"));
    }
    let mut data = vec![0; len];
    stream.read_exact(&mut data)?;
    Ok(data)
}

impl Secure {
    pub fn establish(mut stream: TcpStream, identity: &Identity, initiator: bool) -> io::Result<Self> {
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
        stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;

        let builder = Builder::new(PATTERN.parse().map_err(bad)?)
            .local_private_key(&identity.private)
            .and_then(|b| b.prologue(PROLOGUE))
            .map_err(bad)?;
        let mut hs: HandshakeState =
            if initiator { builder.build_initiator() } else { builder.build_responder() }.map_err(bad)?;
        let mut buffer = vec![0u8; 1024];
        while !hs.is_handshake_finished() {
            if hs.is_my_turn() {
                let n = hs.write_message(&[], &mut buffer).map_err(bad)?;
                write_frame(&mut stream, &buffer[..n])?;
            } else {
                let data = read_frame(&mut stream)?;
                hs.read_message(&data, &mut buffer).map_err(bad)?;
            }
        }
        let hash = hs.get_handshake_hash().to_vec();
        let peer_key = to_hex(hs.get_remote_static().ok_or_else(|| bad("нет ключа собеседника"))?);
        let noise = Arc::new(hs.into_stateless_transport_mode().map_err(bad)?);
        Ok(Self {
            reader: SecureReader {
                stream: BufReader::with_capacity(256 * 1024, stream.try_clone()?),
                noise: noise.clone(),
                nonce: 0,
                limit: 64 * 1024,
                record: Vec::new(),
                plain: Vec::new(),
                message: Vec::new(),
            },
            writer: SecureWriter { stream, noise, nonce: 0, out: Vec::new(), plain: Vec::new() },
            peer_key,
            hash,
            initiator,
        })
    }

    pub fn set_timeouts(&self, read: Option<Duration>, write: Option<Duration>) -> io::Result<()> {
        self.writer.stream.set_read_timeout(read)?;
        self.writer.stream.set_write_timeout(write)
    }

    pub fn socket(&self) -> io::Result<TcpStream> {
        self.writer.stream.try_clone()
    }

    fn proof(&self, key: &[u8], initiator: bool) -> Vec<u8> {
        let mut h = Blake2s256::new();
        h.update(b"kvm-share pairing proof");
        h.update([initiator as u8]);
        h.update((key.len() as u64).to_be_bytes());
        h.update(key);
        h.update(&self.hash);
        h.finalize().to_vec()
    }

    /// Проверить, что на обеих сторонах введён один код. `Ok(false)` — коды
    /// не совпали. Инициатор доказывает знание кода первым.
    pub fn pair(&mut self, code: &str) -> io::Result<bool> {
        let password = Password::new(code.as_bytes());
        // Хеш рукопожатия в именах сторон привязывает код к этому каналу.
        let a = SpakeId::new(&[b"controlled", &self.hash[..]].concat());
        let b = SpakeId::new(&[b"main", &self.hash[..]].concat());
        let (state, message) = if self.initiator {
            Spake2::<Ed25519Group>::start_a(&password, &a, &b)
        } else {
            Spake2::<Ed25519Group>::start_b(&password, &a, &b)
        };
        self.writer.send(&message)?;
        let theirs: Vec<u8> = self.reader.recv()?;
        // Испорченное сообщение даёт пустой ключ, и проверка ниже не пройдёт.
        let key = state.finish(&theirs).unwrap_or_default();
        let (mine, expected) = (self.proof(&key, self.initiator), self.proof(&key, !self.initiator));

        if self.initiator {
            self.writer.send(&mine)?;
            // Пустой ответ означает «код неверный».
            let answer: Vec<u8> = self.reader.recv()?;
            Ok(!key.is_empty() && same(&answer, &expected))
        } else {
            let proof: Vec<u8> = self.reader.recv()?;
            let ok = !key.is_empty() && same(&proof, &expected);
            // Ошибку отправки не возвращаем: проверенный код — это уже попытка.
            let _ = self.writer.send(&if ok { mine } else { Vec::new() });
            Ok(ok)
        }
    }
}

/// Сравнение без утечки по времени.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |acc, (x, y)| acc | (x ^ y)) == 0
}

pub fn new_code() -> String {
    let mut bytes = [0u8; 4];
    getrandom::fill(&mut bytes).expect("системный генератор случайных чисел");
    format!("{:06}", u32::from_le_bytes(bytes) % 1_000_000)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    fn channel() -> (Secure, Secure) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let client = thread::spawn(move || {
            Secure::establish(TcpStream::connect(address).unwrap(), &Identity::generate().unwrap(), true).unwrap()
        });
        let server = Secure::establish(listener.accept().unwrap().0, &Identity::generate().unwrap(), false).unwrap();
        (client.join().unwrap(), server)
    }

    #[test]
    fn large_and_small_messages() {
        let (mut a, mut b) = channel();
        b.reader.set_limit(8 << 20);
        let big: Vec<u8> = (0..3_000_000u32).map(|i| i as u8).collect();
        let expected = big.clone();
        let t = thread::spawn(move || {
            a.writer.queue(&"привет").unwrap();
            a.writer.queue(&big).unwrap();
            a.writer.send(&7u32).unwrap();
        });
        assert_eq!(b.reader.recv::<String>().unwrap(), "привет");
        assert_eq!(b.reader.recv::<Vec<u8>>().unwrap(), expected);
        assert_eq!(b.reader.recv::<u32>().unwrap(), 7);
        t.join().unwrap();
    }

    #[test]
    fn oversized_message_is_refused() {
        let (mut a, mut b) = channel();
        b.reader.set_limit(1000);
        a.writer.send(&vec![1u8; 5000]).unwrap();
        assert!(b.reader.recv::<Vec<u8>>().is_err());
    }

    #[test]
    fn pairing_accepts_only_the_same_code() {
        for (code, ok) in [("123456", true), ("654321", false)] {
            let (mut a, mut b) = channel();
            let t = thread::spawn(move || a.pair(code).unwrap());
            assert_eq!(b.pair("123456").unwrap(), ok);
            assert_eq!(t.join().unwrap(), ok);
        }
    }

    #[test]
    fn garbage_is_not_a_handshake() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let mut s = TcpStream::connect(address).unwrap();
        s.write_all(b"GET / HTTP/1.1\r\n\r\n").unwrap();
        assert!(Secure::establish(listener.accept().unwrap().0, &Identity::generate().unwrap(), false).is_err());
    }
}
