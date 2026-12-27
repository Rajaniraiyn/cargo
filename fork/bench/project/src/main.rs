use serde::Serialize;

#[derive(Serialize)]
struct Greeting {
    name: String,
}

#[derive(Debug, thiserror::Error)]
#[error("`{0}` is not a name")]
struct NotAName(String);

fn main() -> anyhow::Result<()> {
    let name = std::env::args().nth(1).unwrap_or("world".into());
    if name.contains(' ') {
        return Err(NotAName(name).into());
    }
    println!("{}", serde_json::to_string(&Greeting { name })?);
    Ok(())
}
