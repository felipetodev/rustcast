//! Sites the user visits often, kept in a JSON file in the app's data folder.

use std::{
    path::{Path, PathBuf},
    sync::Mutex,
};

use serde::{Deserialize, Serialize};
use url::Url;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Favorite {
    pub id: String,
    pub title: String,
    pub url: String,
}

pub struct Favorites {
    path: PathBuf,
    items: Mutex<Vec<Favorite>>,
}

impl Favorites {
    /// Loads the favorites stored at `path`. A first run starts with a couple of
    /// streaming sites so the home screen is not empty.
    pub fn load(path: impl AsRef<Path>) -> Self {
        let path = path.as_ref().to_owned();
        let items = match std::fs::read_to_string(&path) {
            Ok(json) => serde_json::from_str(&json).unwrap_or_else(|err| {
                eprintln!("[favorites] ignoring unreadable {}: {err}", path.display());
                Vec::new()
            }),
            Err(_) => vec![favorite("Twitch", "https://www.twitch.tv/"), favorite("Kick", "https://kick.com/")],
        };
        Self { path, items: Mutex::new(items) }
    }

    pub fn list(&self) -> Vec<Favorite> {
        self.items.lock().unwrap().clone()
    }

    /// Saves a site. Saving one that is already there just updates its title.
    pub fn add(&self, title: &str, url: &str) -> Result<Vec<Favorite>, String> {
        let url = Url::parse(url.trim()).map_err(|_| "La dirección no es válida.".to_owned())?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err("Solo se pueden guardar páginas web.".into());
        }
        let title = match title.trim() {
            "" => url.host_str().unwrap_or(url.as_str()).trim_start_matches("www.").to_owned(),
            title => title.to_owned(),
        };

        let mut items = self.items.lock().unwrap();
        match items.iter_mut().find(|item| item.url == url.as_str()) {
            Some(existing) => existing.title = title,
            None => items.push(favorite(&title, url.as_str())),
        }
        self.save(&items)?;
        Ok(items.clone())
    }

    pub fn remove(&self, id: &str) -> Result<Vec<Favorite>, String> {
        let mut items = self.items.lock().unwrap();
        items.retain(|item| item.id != id);
        self.save(&items)?;
        Ok(items.clone())
    }

    fn save(&self, items: &[Favorite]) -> Result<(), String> {
        let failed = |err: std::io::Error| format!("No se pudieron guardar los favoritos: {err}");
        if let Some(folder) = self.path.parent() {
            std::fs::create_dir_all(folder).map_err(failed)?;
        }
        let json = serde_json::to_string_pretty(items).map_err(|err| failed(err.into()))?;
        std::fs::write(&self.path, json).map_err(failed)
    }
}

fn favorite(title: &str, url: &str) -> Favorite {
    Favorite { id: uuid::Uuid::new_v4().simple().to_string(), title: title.to_owned(), url: url.to_owned() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file() -> PathBuf {
        std::env::temp_dir().join(format!("rustcast-test-{}", uuid::Uuid::new_v4())).join("favorites.json")
    }

    #[test]
    fn first_run_offers_starter_sites() {
        let favorites = Favorites::load(temp_file());
        let titles: Vec<String> = favorites.list().into_iter().map(|item| item.title).collect();
        assert_eq!(titles, ["Twitch", "Kick"]);
    }

    #[test]
    fn favorites_survive_a_restart() {
        let path = temp_file();
        let favorites = Favorites::load(&path);
        favorites.add("Mi canal", "https://www.twitch.tv/alguien").unwrap();
        let twitch = favorites.list()[0].id.clone();
        favorites.remove(&twitch).unwrap();

        let reloaded = Favorites::load(&path);
        let saved: Vec<(String, String)> = reloaded.list().into_iter().map(|item| (item.title, item.url)).collect();
        assert_eq!(
            saved,
            [
                ("Kick".to_owned(), "https://kick.com/".to_owned()),
                ("Mi canal".to_owned(), "https://www.twitch.tv/alguien".to_owned()),
            ]
        );
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn saving_a_site_twice_keeps_one_entry() {
        let path = temp_file();
        let favorites = Favorites::load(&path);
        favorites.add("Antes", "https://example.com/tv").unwrap();
        let items = favorites.add("Después", "https://example.com/tv").unwrap();

        let matching: Vec<&Favorite> = items.iter().filter(|item| item.url == "https://example.com/tv").collect();
        assert_eq!(matching.len(), 1);
        assert_eq!(matching[0].title, "Después");
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn untitled_favorites_are_named_after_their_site() {
        let path = temp_file();
        let favorites = Favorites::load(&path);
        let items = favorites.add("  ", "https://www.example.com/watch").unwrap();
        assert_eq!(items.last().unwrap().title, "example.com");
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn only_web_pages_can_be_saved() {
        let favorites = Favorites::load(temp_file());
        assert!(favorites.add("x", "file:///etc/passwd").is_err());
        assert!(favorites.add("x", "not a url").is_err());
        assert_eq!(favorites.list().len(), 2);
    }

    #[test]
    fn an_empty_list_stays_empty_after_a_restart() {
        let path = temp_file();
        let favorites = Favorites::load(&path);
        for item in favorites.list() {
            favorites.remove(&item.id).unwrap();
        }
        // The starter sites must not reappear once the user removed them.
        assert!(Favorites::load(&path).list().is_empty());
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
}
