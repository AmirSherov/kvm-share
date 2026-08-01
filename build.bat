@echo off
REM Собирает папку dist\kvm\ и упаковывает её в dist\kvm-share-windows.zip
setlocal

echo [1/4] Установка зависимостей...
python -m pip install --upgrade pip
python -m pip install -r requirements.txt || goto :error

echo [2/4] Очистка предыдущей сборки...
if exist build rmdir /s /q build
if exist dist rmdir /s /q dist

echo [3/4] Сборка папки kvm\ (onedir)...
python -m PyInstaller kvm.spec --noconfirm || goto :error

echo [4/4] Упаковка в ZIP...
powershell -NoProfile -Command "Compress-Archive -Path 'dist\kvm\*' -DestinationPath 'dist\kvm-share-windows.zip' -Force" || goto :error

echo.
echo Готово:
echo   Папка : %CD%\dist\kvm\kvm.exe
echo   Архив : %CD%\dist\kvm-share-windows.zip
echo Распакуйте архив на обоих ПК и запускайте kvm.exe из папки.
goto :eof

:error
echo.
echo Сборка не удалась. Смотрите сообщение выше.
exit /b 1
