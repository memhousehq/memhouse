// SPDX-License-Identifier: Apache-2.0
//! The `memhouse` program; everything is in the library next to it.

#[tokio::main]
async fn main() {
    memhouse_cli::main_with("memhouse", None).await
}
