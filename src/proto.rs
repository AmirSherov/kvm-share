//! Сообщения между двумя ПК.
//!
//! Соединения раздельные: `Control` — ввод и служебные команды (маленькие, срочные),
//! `Bulk` — буфер обмена и файлы, `Video` — картинка второго монитора.
//! Так копирование гигабайтов не тормозит мышь.
//! Новые варианты добавляются только в конец: postcard кодирует их номером.

use serde::{Deserialize, Serialize};

use crate::geometry::{Desktop, Rect};

pub const PROTOCOL: u16 = 3;
pub const DEFAULT_PORT: u16 = 5555;

pub const MAX_CONTROL_MESSAGE: usize = 1 << 20;
pub const MAX_BULK_MESSAGE: usize = 256 << 20;
pub const MAX_VIDEO_MESSAGE: usize = 32 << 20;
/// Размер одного запроса на чтение файла.
pub const CHUNK: u32 = 256 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Channel {
    Control,
    Bulk,
    Video,
}

/// Первое сообщение управляемого ПК после шифрованного рукопожатия.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Hello {
    pub protocol: u16,
    pub channel: Channel,
    pub name: String,
    /// Управляемый ПК ещё не знает ключ главного и хочет сопряжения.
    pub want_pairing: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Welcome {
    Ok { name: String },
    /// Нужен код: дальше идёт обмен SPAKE2.
    PairingRequired { name: String },
    /// Главный ПК сейчас не принимает новые устройства.
    PairingClosed,
    ProtocolMismatch(u16),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Button {
    Left,
    Right,
    Middle,
    X1,
    X2,
}

impl Button {
    pub const ALL: [Button; 5] = [Button::Left, Button::Right, Button::Middle, Button::X1, Button::X2];
}

/// Клавиша передаётся скан-кодом, чтобы работала раскладка второго ПК.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Key {
    pub vk: u16,
    pub scan: u16,
    pub extended: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Ctl {
    Screens(Desktop),
    /// Полоски у краёв экрана, куда можно бросать файлы.
    Edges(Vec<Rect>),
    Enter { x: i32, y: i32 },
    Leave,
    Move { x: i32, y: i32 },
    /// Относительное движение — режим для игр и 3D-программ.
    MoveRelative { dx: i32, dy: i32 },
    Button { button: Button, down: bool },
    Wheel { horizontal: bool, delta: i32 },
    Key { key: Key, down: bool },
    Ping(u64),
    Pong(u64),
    /// «Отправь мне файлы из своего буфера обмена».
    SendClipboardFiles,
    LockScreen,
    /// Второй ПК разорвал сопряжение.
    Unpair,
    /// От главного: режим второго монитора включён или выключен.
    /// От управляемого: просьба включить или выключить его.
    Monitor(bool),
}

/// Главный ПК → экран второго монитора.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Video {
    /// Размер картинки; дальше идёт новый поток H.264.
    Start { width: u32, height: u32, fps: u32 },
    Frame { id: u32, #[serde(with = "serde_bytes")] data: Vec<u8> },
    /// Левый верхний угол курсора в пикселях картинки; `None` — курсора здесь нет.
    Cursor(Option<(i32, i32)>),
    /// Рисунок курсора: RGBA, прозрачность 1 значит «инвертировать фон».
    CursorShape { width: u32, height: u32, #[serde(with = "serde_bytes")] rgba: Vec<u8> },
    KeepAlive,
}

/// Экран второго монитора → главный ПК.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum VideoReply {
    /// Кадр показан.
    Shown(u32),
    /// Декодер сбился, нужен ключевой кадр.
    NeedKey,
    KeepAlive,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ClipItem {
    Text(String),
    /// Форматы Windows с одинаковой раскладкой байт на обоих ПК.
    Named(String, #[serde(with = "serde_bytes")] Vec<u8>),
    Dib(#[serde(with = "serde_bytes")] Vec<u8>),
}

/// Один файл или папка внутри предложения.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// Относительный путь через `/`.
    pub path: String,
    pub dir: bool,
    pub size: u64,
    /// Время изменения в FILETIME (100 нс с 1601 года); 0 — неизвестно.
    pub mtime: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Bulk {
    /// lz4(postcard(Vec<ClipItem>))
    Clipboard(#[serde(with = "serde_bytes")] Vec<u8>),
    /// В буфере обмена файлы: содержимое запрашивается при вставке.
    ClipboardFiles { offer: u64 },
    /// Отправка файлов в папку загрузок второго ПК.
    Push { offer: u64, title: String },
    GetManifest { request: u64, offer: u64 },
    Manifest { request: u64, result: Result<Vec<Entry>, String> },
    Read { request: u64, offer: u64, index: u32, offset: u64, len: u32 },
    Data { request: u64, #[serde(with = "data_result")] result: Result<Vec<u8>, String> },
    /// Получатель закончил с предложением.
    Finished { offer: u64, error: Option<String> },
    /// Отправитель передумал.
    Cancel { offer: u64 },
    KeepAlive,
}

mod data_result {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use serde_bytes::{ByteBuf, Bytes};

    pub fn serialize<S: Serializer>(v: &Result<Vec<u8>, String>, s: S) -> Result<S::Ok, S::Error> {
        match v {
            Ok(data) => Ok::<_, &str>(Bytes::new(data)).serialize(s),
            Err(e) => Err::<&Bytes, _>(e.as_str()).serialize(s),
        }
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Result<Vec<u8>, String>, D::Error> {
        Ok(Result::<ByteBuf, String>::deserialize(d)?.map(ByteBuf::into_vec))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_survive_encoding() {
        let list = [
            Bulk::Data { request: 7, result: Ok(vec![1, 2, 3]) },
            Bulk::Data { request: 7, result: Err("нет файла".into()) },
            Bulk::Push { offer: 1, title: "Отчёт".into() },
        ];
        for m in list {
            let bytes = postcard::to_stdvec(&m).unwrap();
            assert_eq!(postcard::from_bytes::<Bulk>(&bytes).unwrap(), m);
        }
        let m = Ctl::Move { x: -5, y: 70000 };
        let bytes = postcard::to_stdvec(&m).unwrap();
        assert!(bytes.len() <= 6);
        assert_eq!(postcard::from_bytes::<Ctl>(&bytes).unwrap(), m);
    }
}
