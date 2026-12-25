/// Far longer than any real name.
const LONGEST: usize = 255;

/// A name that can be saved to disk. Only `new` makes one, so nothing gets around its checks.
///
/// It can't be a path, but the name itself can still say something about the user.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SafeName(Box<str>);

impl SafeName {
    /// `None` if it could be a path or isn't a normal name. Then the name is unknown. Never use
    /// something else in its place.
    pub fn new(name: &str) -> Option<Self> {
        let is_safe = !name.is_empty()
            && name.len() <= LONGEST
            && !name.contains(|c: char| c == '/' || c.is_control());
        is_safe.then(|| Self(name.into()))
    }

    /// The last part of a path, without the folders it's in.
    pub fn last_part_of(path: &str) -> Option<Self> {
        path.rsplit('/').next().and_then(Self::new)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_takes_names() {
        for name in ["node", "2.1.269", "Some App Helper (Renderer)", "名前"] {
            assert_eq!(SafeName::new(name).unwrap().as_str(), name);
        }
        let long = "x".repeat(255);
        assert!(SafeName::new(&long).is_some());
        let too_long = long + "x";
        for name in [
            "",
            "/",
            "/Users/me/tool",
            "me/tool",
            "a\nb",
            "a\0b",
            &too_long,
        ] {
            assert_eq!(SafeName::new(name), None, "{name:?}");
        }
    }

    #[test]
    fn leaves_out_the_folders() {
        let name = SafeName::last_part_of("/Users/me/Secret/Thing.app").unwrap();
        assert_eq!(name.as_str(), "Thing.app");
        assert_eq!(SafeName::last_part_of("/Users/me/Secret/"), None);
    }
}
