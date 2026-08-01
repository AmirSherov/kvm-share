@echo off
REM Сборка одного исполняемого файла dist\kvm.exe
setlocal

echo [1/3] Установка зависимостей...
python -m pip install --upgrade pip
python -m pip install -r requirements.txt || goto :error

echo [2/3] Очистка предыдущей сборки...
if exist build rmdir /s /q build
if exist dist rmdir /s /q dist

echo [3/3] Сборка kvm.exe...
python -m PyInstaller kvm.spec --noconfirm || goto :error

echo.
echo Готово: %CD%\dist\kvm.exe
echo Скопируйте этот файл на оба компьютера и просто запустите двойным кликом.
goto :eof

:error
echo.
echo Сборка не удалась. Смотрите сообщение выше.
exit /b 1
