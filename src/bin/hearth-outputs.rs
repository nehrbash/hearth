fn main() -> anyhow::Result<()> {
    hearth::outputs::run(std::env::args().skip(1))
}
