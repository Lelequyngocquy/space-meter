# Hướng Dẫn Scripts Local (Debug & Release SpaceMeter)

> Toàn bộ thư mục `/scripts/` đã được ignore trong `.gitignore`, chỉ dùng cục bộ trên máy cá nhân.

---

## 0. Chạy & Dừng nhanh bản Debug (`start.ps1` / `stop.ps1`)

```powershell
# Build debug + bật Service console (tự hỏi quyền Admin UAC) + chờ Pipe sẵn sàng + bật Tray & UI
.\scripts\start.ps1

# Hoặc chạy đúng dạng Windows Service nền (LocalSystem: SpaceMeterService) + Tray & UI
.\scripts\start.ps1 -AsService

# Mở lại nhanh không cần build lại
.\scripts\start.ps1 -NoBuild

# Các tùy chọn khác: -Release | -AsService | -ServiceOnly | -NoTray | -NoUi
.\scripts\start.ps1 -Release -AsService

# Dừng sạch UI + Tray + Service (tự hỏi UAC nếu cần dừng service đang chạy quyền Admin)
.\scripts\stop.ps1
```

---

## Đổi Version & Release (Trên nhánh `main`)

> Mặc định bạn đã tự chuyển sang nhánh `main` (`git branch --show-current` là `main`) trước khi chạy.

---

## Bước 1 — Đổi version tự động

```powershell
# Chế độ nhập tương tác (khuyến nghị)
.\scripts\bump-version.ps1

# Hoặc xem trước file sẽ đổi (chưa ghi ra đĩa)
.\scripts\bump-version.ps1 v0.2.0 --dry-run

# Hoặc truyền trực tiếp tag mới
.\scripts\bump-version.ps1 v0.2.0
```

Script tự động cập nhật đồng bộ **9 file + `Cargo.lock`** (`Cargo.toml`, `Cargo.lock`, Inno Setup `.iss`, WiX `.wxs`, `package-release.ps1`, 4 file WinGet `.yaml`, `README.md`) và in sẵn các lệnh bên dưới theo đúng tên tag bạn vừa nhập.

---

## Bước 2 — Kiểm tra thay đổi (Tùy chọn)

```powershell
git status
git diff
```

*(Tùy chọn)* Đóng gói thử local vào `target\dist\` (ẩn khỏi Git) trước khi đẩy:

```powershell
.\packaging\package-release.ps1
Get-ChildItem .\target\dist\
```

---

## Bước 3 — Commit, đẩy `main` & đẩy Tag để GitHub Actions tự build

> **Lưu ý:** Luôn đẩy `origin main` **trước**, rồi mới đẩy tag `$TAG` để workflow `.github/workflows/release.yml` xác nhận commit đã nằm trên `origin/main` và tự động build + phát hành lên **GitHub Releases**.

```powershell
$TAG = "v0.2.0"
git add -A
git commit -m "chore(release): bump version to $TAG"
git push origin main
git tag -a $TAG -m "Release $TAG"
git push origin $TAG
```

### Hoặc chạy dạng an toàn (tự dừng ngay nếu có lệnh lỗi)

```powershell
$TAG = "v0.2.0"
$steps = @(
    { git add -A },
    { git commit -m "chore(release): bump version to $TAG" },
    { git push origin main },
    { git tag -a $TAG -m "Release $TAG" },
    { git push origin $TAG }
)
foreach ($step in $steps) {
    & $step
    if ($LASTEXITCODE -ne 0) { throw "Stopped: git command failed with exit code $LASTEXITCODE" }
}
```

---

## Xử Lý Khi Gắn Nhầm Tag (Rollback / Re-tag)

### Chưa `git push` tag lên GitHub
```powershell
$TAG = "v0.2.0"
git tag -d $TAG
```

### Đã `git push` tag lên GitHub nhưng cần gắn lại
```powershell
$TAG = "v0.2.0"
git tag -d $TAG
git push origin ":refs/tags/$TAG"
```
Sau khi sửa xong trên `main`, tạo và đẩy lại tag bằng 2 lệnh:
```powershell
git tag -a $TAG -m "Release $TAG"
git push origin $TAG
```
