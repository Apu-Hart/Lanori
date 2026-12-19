extern crate proc_macro;
use proc_macro::TokenStream;
use std::time::{SystemTime, UNIX_EPOCH};

#[proc_macro]
pub fn compile_time(_: TokenStream) -> TokenStream {
    lazy_static::lazy_static! {
        static ref TIMESTAMP: u128 = match std::env::var("SOURCE_DATE_EPOCH") {
            Ok(value) => value.parse::<u64>().expect("invalid SOURCE_DATE_EPOCH") as u128 * 1000,
            Err(std::env::VarError::NotPresent) => SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock before Unix epoch")
                .as_millis(),
            Err(error) => panic!("invalid SOURCE_DATE_EPOCH: {error}"),
        };
    }

    format!("({}u128)", *TIMESTAMP).parse().unwrap()
}