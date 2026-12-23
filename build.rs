//! Кладёт в программу загрузчик для сервера. Его заранее собирает `release.ps1`.
//! Без него всё остальное работает, но поставить загрузчик на сервер нельзя.

use std::{env, fs, path::Path};

fn main() {
    println!("cargo::rerun-if-env-changed=TORRENTSPEEDY_LOADER");
    let out = Path::new(&env::var_os("OUT_DIR").unwrap()).join("loader.gz");
    match env::var_os("TORRENTSPEEDY_LOADER") {
        Some(file) => {
            println!("cargo::rerun-if-changed={}", Path::new(&file).display());
            fs::copy(&file, out).expect("нет файла из TORRENTSPEEDY_LOADER");
        }
        None => fs::write(out, []).unwrap(),
    }
}
