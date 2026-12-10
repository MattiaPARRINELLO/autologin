//! Suit les variables de marque pour que Cargo recompile la variante quand
//! elles changent. Sans cela, `option_env!` ne declenche aucune recompilation.

fn main() {
    for name in [
        "CHECKMATE_BRAND_NAME",
        "CHECKMATE_BRAND_DISTRIBUTION",
        "CHECKMATE_BRAND_ALTERNATE",
    ] {
        println!("cargo:rerun-if-env-changed={name}");
    }
}
