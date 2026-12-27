# Blackbox — AI Flight Recorder & Time-Travel Debugger

Merekam event perubahan file ke SQLite lokal (`blackbox.db`), lalu memakai AI agent untuk menganalisis keluhan error dan mengusulkan fix (kill proses / restore file) yang harus disetujui manusia.

## Fitur

- **GUI desktop** (default saat `blackbox.exe` dijalankan tanpa argumen): timeline event, status port (8000/5432/80/443), diff viewer, AI Diagnose + Approve/Reject fix, Settings, pilih folder yang di-watch langsung dari aplikasi.
- **CLI**: `blackbox watch <folder>` dan `blackbox diagnose "<keluhan>"` (perilaku lama tidak berubah).
- **Konfigurasi GUI**: `%APPDATA%\Blackbox\config.json` (folder, API_KEY, API_URL, MODEL). Database GUI: `%APPDATA%\Blackbox\blackbox.db`.

## Build

Butuh Rust (MSVC toolchain).

```powershell
cargo build --release
cargo test
```

Hasil: `target\release\blackbox.exe` (self-contained, CRT statis).

## Membuat Installer Windows

1. Install [Inno Setup 6](https://jrsoftware.org/isdl.php) (menyertakan `ISCC.exe`).
2. Dari root project, setelah `cargo build --release`:

```powershell
iscc installer.iss
```

Hasil: `dist\BlackboxSetup.exe`. Installer memasang ke `%LOCALAPPDATA%\Programs\Blackbox` (tanpa admin), membuat shortcut Start Menu (dan opsional Desktop), serta uninstaller.

## Menjalankan

- **GUI**: double-click `blackbox.exe` / shortcut, atau `blackbox gui`.
- **CLI watch**: `blackbox watch C:\path\project` (rekam ke `blackbox.db` di folder kerja saat ini).
- **CLI diagnose**: `blackbox diagnose "port 8000 bentrok saat laravel"` (pakai `blackbox.db` di folder kerja saat ini).

Bantuan: `blackbox --help`.

## Konfigurasi AI

Prioritas: **Settings di GUI** → environment variable → `.env` di folder kerja → default.

| Key | Default |
|-----|---------|
| `API_KEY` | (wajib) |
| `API_URL` | `https://openrouter.ai/api/v1/chat/completions` |
| `MODEL` | `openai/gpt-4o-mini` |

Untuk CLI, salin `.env.example` menjadi `.env` lalu isi `API_KEY`. Untuk GUI, buka tombol **Settings** di kanan atas (API_KEY ditampilkan tersamar).

## Catatan

- `blackbox.exe` memakai subsystem console agar output CLI tetap sama; saat dibuka dari shortcut GUI, jendela console ikut terbuka dan harus dibiarkan terbuka selama aplikasi berjalan.
- Watcher memakai folder yang tersimpan; menutup aplikasi menghentikan watcher dengan rapi.
