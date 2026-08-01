# PyInstaller spec: собирает всё в один kvm.exe
# Сборка:  pyinstaller kvm.spec --noconfirm

block_cipher = None

analysis = Analysis(
    ["kvm.py"],
    pathex=["."],
    binaries=[],
    datas=[],
    hiddenimports=[
        "kvmshare",
        "kvmshare.cli",
        "kvmshare.client",
        "kvmshare.clipboard",
        "kvmshare.filetransfer",
        "kvmshare.protocol",
        "kvmshare.server",
        "kvmshare.winapi",
        "pynput.keyboard._win32",
        "pynput.mouse._win32",
        "win32clipboard",
        "win32con",
        "PIL.BmpImagePlugin",
        "PIL.PngImagePlugin",
    ],
    hookspath=[],
    runtime_hooks=[],
    excludes=["tkinter", "matplotlib", "numpy", "pytest"],
    cipher=block_cipher,
)

pyz = PYZ(analysis.pure, analysis.zipped_data, cipher=block_cipher)

exe = EXE(
    pyz,
    analysis.scripts,
    analysis.binaries,
    analysis.zipfiles,
    analysis.datas,
    name="kvm",
    debug=False,
    strip=False,
    # UPX-сжатие — частый триггер ложных срабатываний антивирусов
    # (тем же приёмом маскируется реальная малварь), поэтому отключено.
    upx=False,
    console=True,          # нужна консоль: программа печатает статус
    disable_windowed_traceback=False,
    icon="assets/icon.ico",
)
