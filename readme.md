Текущая версия просто выводит видео из 48.rom, скорее всего есть баги

ПРоблемы решились через:
# Remove the corrupted uefi crate cache
rm -rf ~/.cargo/registry/src/index.crates.io-*/uefi-0.33.0
rm -rf ~/.cargo/registry/cache/index.crates.io-*/uefi-0.33.0.crate

# Clean your project build artifacts
cargo clean

# Rebuild
cargo build --target x86_64-unknown-uefi
