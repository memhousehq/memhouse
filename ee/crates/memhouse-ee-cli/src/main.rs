// SPDX-License-Identifier: LicenseRef-MemHouse-Commercial
//! `memhouse-ee`: the `memhouse` program with the commercial features. Everything `memhouse` does,
//! it does; `memhouse-ee layers` and the routes under `/v1/policy-layers` are added.

#[tokio::main]
async fn main() {
    let extension = memhouse_server::Extension { engine: memhouse_ee_policy::layered, routes: memhouse_ee_policy::http::routes };
    memhouse_server::extend(extension).expect("the only extension of this process");
    memhouse_cli::main_with("memhouse-ee", Some(memhouse_ee_policy::cli::command())).await
}
