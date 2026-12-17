//! Read a search and its results from Python, then send both back through Serde.
mod all;
mod models;

use models::{Matches, Search, State};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let pair: (Search, Matches) = serde_json::from_reader(std::io::stdin())?;
    let books = &pair.1.by_category["fiction"];
    assert_eq!(books[0].state, State::InStock);
    assert_eq!(books[1].state, State::Unknown2); // declared wire value "unknown"
    assert_eq!(books[2].state, State::Unknown("on-order".into()));
    assert_eq!(books[0].subtitle, None);
    assert_eq!(books[1].subtitle, Some(None));
    assert_eq!(books[2].subtitle, Some(Some(String::new())));
    serde_json::to_writer(std::io::stdout(), &pair)?;
    Ok(())
}
