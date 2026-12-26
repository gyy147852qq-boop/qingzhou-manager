@echo off
chcp 65001 >nul
cd /d "%~dp0"
cargo build --release
if errorlevel 1 (
  echo 构建失败
  pause
  exit /b 1
)
if not exist dist mkdir dist
copy /y "target\release\qingzhou-manager.exe" "dist\轻舟电脑管家.exe" >nul
echo 已生成 dist\轻舟电脑管家.exe