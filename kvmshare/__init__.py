"""Software KVM: одна мышь и клавиатура на два компьютера по локальной сети."""

__version__ = "1.1.0"


def main():
    from .cli import parse_args

    args = parse_args()
    if args.role == "server":
        from .server import Server
        instance = Server(port=args.port,
                          side=args.side,
                          sensitivity=args.sensitivity,
                          sync_clipboard=not args.no_clipboard,
                          download_dir=args.download_dir)
        title = f"KVM Share — сервер ({args.side})"
    else:
        from .client import Client
        instance = Client(host=args.host,
                          port=args.port,
                          sync_clipboard=not args.no_clipboard,
                          download_dir=args.download_dir)
        title = f"KVM Share — клиент ({args.host})"

    if getattr(args, "tray", False):
        from .tray import run_with_tray
        run_with_tray(instance, title)
    else:
        instance.run()
