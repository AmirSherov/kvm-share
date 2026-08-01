"""Разбор аргументов и интерактивный выбор роли при запуске без параметров."""

import argparse
import sys

from .filetransfer import default_download_dir

SIDES = ("left", "right", "top", "bottom")


def _ask(prompt, allowed=None, default=None):
    while True:
        answer = input(prompt).strip()
        if not answer and default is not None:
            return default
        if allowed is None:
            if answer:
                return answer
        elif answer.lower() in allowed:
            return answer.lower()


def interactive_setup():
    print("=" * 52)
    print("  Software KVM — управление вторым ПК по локальной сети")
    print("=" * 52)
    role = _ask("Роль:  1) сервер — моя мышь и клавиатура основные\n"
                "       2) клиент — этим ПК управляют\n"
                "Выбор [1/2]: ", allowed={"1", "2"})
    port = int(_ask("Порт [5555]: ", default="5555"))
    tray = _ask("Свернуть в трей (спрятать окно консоли, чтобы случайно "
                "не закрыть)? [Y/n]: ", allowed={"y", "n", ""}, default="y") != "n"

    if role == "1":
        side = _ask(f"Где стоит второй ПК {SIDES}: ", allowed=set(SIDES))
        return argparse.Namespace(role="server", port=port, side=side,
                                  sensitivity=1.0, no_clipboard=False,
                                  download_dir=None, tray=tray)

    host = _ask("IP адрес сервера: ")
    return argparse.Namespace(role="client", host=host, port=port,
                              no_clipboard=False, download_dir=None, tray=tray)


def parse_args(argv=None):
    argv = sys.argv[1:] if argv is None else argv

    parser = argparse.ArgumentParser(
        prog="kvm",
        description="Управление вторым компьютером мышью и клавиатурой первого")
    sub = parser.add_subparsers(dest="role")

    common = argparse.ArgumentParser(add_help=False)
    common.add_argument("--port", type=int, default=5555)
    common.add_argument("--no-clipboard", action="store_true",
                        help="не синхронизировать буфер обмена")
    common.add_argument("--download-dir", default=None,
                        help=f"куда складывать принятые файлы "
                             f"(по умолчанию {default_download_dir()})")
    common.add_argument("--tray", action="store_true",
                        help="свернуть в трей и спрятать окно консоли")

    server = sub.add_parser("server", parents=[common],
                            help="ПК, чьи мышь и клавиатура основные")
    server.add_argument("--side", choices=SIDES, required=True,
                        help="где стоит второй ПК относительно этого")
    server.add_argument("--sensitivity", type=float, default=1.0,
                        help="множитель скорости курсора на удалённом ПК")

    client = sub.add_parser("client", parents=[common],
                            help="ПК, которым управляют удалённо")
    client.add_argument("--host", required=True, help="IP адрес сервера")

    if not argv:
        return interactive_setup()
    return parser.parse_args(argv)
