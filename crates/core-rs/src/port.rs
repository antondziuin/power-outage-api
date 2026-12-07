//! The Rust API of the `core` unit. Until slices C0 and C1 it only names the switch of core
//! mode; the core itself is built in rust/app (`src/core.rs`, `src/core/`) per
//! rust/notes/p5-routes-plan.md section 5.

pub mod api {
    /// The environment variable that switches rust/app to core mode: `POWER_RUST_CORE=1`
    /// (ADR-033 D1). Read by the core-mode branch of `main.rs` (slice C0); door mode ignores it.
    pub const CORE_MODE: &str = "POWER_RUST_CORE";
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_switch_is_the_one_of_adr_033() {
        assert_eq!(super::api::CORE_MODE, "POWER_RUST_CORE");
    }
}
