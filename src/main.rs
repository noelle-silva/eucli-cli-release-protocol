fn main() {
    std::process::exit(eucli_cli_release_protocol::cli::run_from_args(
        std::env::args_os(),
    ));
}
