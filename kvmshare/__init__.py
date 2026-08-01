"""Software KVM: одна мышь и клавиатура на два компьютера по локальной сети."""

__version__ = "0.2.0"


def main():
    from .cli import parse_args

    args = parse_args()
    if args.role == "server":
        from .server import Server
        Server(port=args.port,
               side=args.side,
               sensitivity=args.sensitivity,
               sync_clipboard=not args.no_clipboard,
               download_dir=args.download_dir).run()
    else:
        from .client import Client
        Client(host=args.host,
               port=args.port,
               sync_clipboard=not args.no_clipboard,
               download_dir=args.download_dir).run()
