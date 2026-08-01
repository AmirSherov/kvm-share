# KVM Share

![Platform](https://img.shields.io/badge/platform-Windows-0078D6?logo=windows)
![Python](https://img.shields.io/badge/python-3.9%2B-blue?logo=python)
![License](https://img.shields.io/badge/license-MIT-green)
![Release](https://img.shields.io/github/v/release/AmirSherov/kvn-share)

Одна мышь и клавиатура на два компьютера по локальной сети — без лишнего
железа. Уводите курсор за край экрана, и он тут же появляется на втором ПК.
Плюс общий буфер обмена и быстрая отправка файлов между машинами.

## Возможности

- **Единый ввод** — мышь и клавиатура одного ПК управляют обоими.
- **Переключение по краю экрана** в любую сторону: `left`, `right`, `top`, `bottom`.
- **Общий буфер обмена** — текст и картинки синхронизируются автоматически в обе стороны.
- **Передача файлов** — одна горячая клавиша отправляет файл или папку на второй ПК.
- **Без сторонних серверов** — всё общение только по вашей локальной сети.

## Скачать

Готовый `kvm.exe` для Windows — на странице
[**Releases → v1.0.0**](https://github.com/AmirSherov/kvn-share/releases/tag/v1.0.0).
Ничего устанавливать не нужно: скопируйте файл на оба компьютера и запустите.

## Быстрый старт

1. Скачайте `kvm.exe` и положите на **оба** компьютера.
2. На компьютере, чьи мышь и клавиатура будут основными, запустите:
   ```
   kvm.exe server --side right
   ```
   (`--side` — где физически стоит второй компьютер: `left` / `right` / `top` / `bottom`)
3. На втором компьютере запустите:
   ```
   kvm.exe client --host 192.168.1.50
   ```
   (укажите реальный IP-адрес первого компьютера в локальной сети)
4. Подведите курсор к нужному краю экрана — управление переключится на второй ПК.

Без аргументов программа сама спросит роль, порт и сторону — просто запустите
`kvm.exe` двойным кликом.

## Горячие клавиши

| Сочетание | Действие |
|---|---|
| `F9` | вручную переключить управление между ПК |
| `Ctrl+Alt+S` | отправить на второй ПК файлы, скопированные в проводнике (`Ctrl+C`) |
| `Ctrl+Alt+Q` | выход с сервера, снимает все перехваты ввода |

## Запуск из исходников

```bash
git clone https://github.com/AmirSherov/kvn-share.git
cd kvn-share
pip install -r requirements.txt
python kvm.py
```

### Параметры

```
python kvm.py server --side right [--port 5555] [--sensitivity 1.0] [--no-clipboard] [--download-dir PATH]
python kvm.py client --host <IP>  [--port 5555]                    [--no-clipboard] [--download-dir PATH]
```

| Флаг | Описание |
|---|---|
| `--side` | где стоит второй ПК: `left` / `right` / `top` / `bottom` (только для `server`) |
| `--sensitivity` | множитель скорости курсора на удалённом ПК (только для `server`) |
| `--port` | TCP-порт (по умолчанию `5555`) |
| `--no-clipboard` | отключить синхронизацию буфера обмена |
| `--download-dir` | куда складывать принятые файлы (по умолчанию `%USERPROFILE%\Downloads\kvm_share`) |

## Сборка своего .exe

```bash
build.bat
```

Соберёт `dist\kvm.exe` через PyInstaller — один файл, без внешних зависимостей.

## Как это устроено

| Файл | Назначение |
|---|---|
| [`kvm.py`](kvm.py) | точка входа |
| [`kvmshare/winapi.py`](kvmshare/winapi.py) | константы Win32, курсор, размеры экрана |
| [`kvmshare/protocol.py`](kvmshare/protocol.py) | кадры «JSON + бинарный payload» поверх TCP |
| [`kvmshare/server.py`](kvmshare/server.py) | перехват ввода, детект края экрана, переключение |
| [`kvmshare/client.py`](kvmshare/client.py) | воспроизведение ввода, переподключение |
| [`kvmshare/clipboard.py`](kvmshare/clipboard.py) | синхронизация буфера обмена |
| [`kvmshare/filetransfer.py`](kvmshare/filetransfer.py) | отправка и приём файлов |
| [`kvmshare/cli.py`](kvmshare/cli.py) | аргументы командной строки и интерактивный запуск |

В режиме удалённого управления курсор на сервере физически замирает по
центру экрана — так и должно быть: движение перехватывается низкоуровневым
хуком Windows до того, как система успевает его применить, и вместо этого
пересчитывается в координаты на экране второго ПК.

## Ограничения

- Роль **сервера** доступна только на Windows (использует low-level хуки `SetWindowsHookEx`). Роль **клиента** работает и на других платформах.
- Трафик не шифруется — предназначено только для доверенной локальной сети.
- Порт (по умолчанию `5555`) должен быть разрешён в брандмауэре на сервере:
  ```powershell
  New-NetFirewallRule -DisplayName "KVM Share" -Direction Inbound -Protocol TCP -LocalPort 5555 -Action Allow
  ```

## Лицензия

[MIT](LICENSE)
