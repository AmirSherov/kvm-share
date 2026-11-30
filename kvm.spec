# PyInstaller spec: onedir-сборка (папка kvm\ с kvm.exe и зависимостями).
#
# Режим onedir выбран намеренно вместо onefile: onefile-стаб при запуске
# распаковывает себя во временную папку — этот паттерн ML-эвристики
# антивирусов принимают за поведение малвари. У onedir такого нет, и
# ложных срабатываний Windows Defender заметно меньше.
#
# Сборка:  pyinstaller kvm.spec --noconfirm  ->  dist\kvm\kvm.exe

import sys

block_cipher = None

# Linux-бэкенд в Windows-сборку не попадает (и наоборот): он тянет evdev,
# которого нет на Windows, а ветка импорта всё равно не выполняется.
_platform_excludes = (["kvmshare.linuxapi", "evdev"] if sys.platform == "win32"
                      else ["kvmshare.winapi"])

analysis = Analysis(
    ["kvm.py"],
    pathex=["."],
    binaries=[],
    datas=[("assets/icon.png", "assets")],
    hiddenimports=[
        "kvmshare",
        "kvmshare.cli",
        "kvmshare.client",
        "kvmshare.clipboard",
        "kvmshare.filetransfer",
        "kvmshare.protocol",
        "kvmshare.server",
        "kvmshare.tray",
        "kvmshare.winapi",
        "pynput.keyboard._win32",
        "pynput.mouse._win32",
        "win32clipboard",
        "win32con",
        "PIL.BmpImagePlugin",
        "PIL.PngImagePlugin",
        "pystray",
        "pystray._win32",
    ],
    hookspath=[],
    runtime_hooks=[],
    excludes=["tkinter", "matplotlib", "numpy", "pytest"] + _platform_excludes,
    cipher=block_cipher,
)

pyz = PYZ(analysis.pure, analysis.zipped_data, cipher=block_cipher)

exe = EXE(
    pyz,
    analysis.scripts,
    [],
    exclude_binaries=True,   # onedir: бинарники кладём рядом, не внутрь exe
    name="kvm",
    debug=False,
    strip=False,
    upx=False,               # UPX — частый триггер ложных срабатываний AV
    console=True,            # нужна консоль: программа печатает статус
    disable_windowed_traceback=False,
    icon="assets/icon.ico",
)

coll = COLLECT(
    exe,
    analysis.binaries,
    analysis.zipfiles,
    analysis.datas,
    strip=False,
    upx=False,
    name="kvm",
)
