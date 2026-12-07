mod metadata;
#[cfg(feature = "llama-server")]
pub(crate) use metadata::model_name;
pub use metadata::validate_shard;

pub struct ShardName<'a> {
    pub prefix: &'a str,
    spelling: &'a str,
    pub part: usize,
    pub total: usize,
}

impl<'a> ShardName<'a> {
    pub fn model_stem(filename: &'a str) -> Option<&'a str> {
        let (stem, extension) = filename.rsplit_once('.')?;
        extension
            .eq_ignore_ascii_case("gguf")
            .then(|| Self::numbered_suffix(filename).map_or(stem, |(prefix, _, _)| prefix))
    }

    pub fn requires_siblings(filename: &'a str) -> bool {
        let Some((_, part, total)) = Self::numbered_suffix(filename) else {
            return false;
        };
        part.trim_start_matches('0') != "1" || total.trim_start_matches('0') != "1"
    }

    pub fn numbering_matches(source: &str, installed: &str) -> bool {
        if !ShardName::requires_siblings(source)
            && !(ShardName::requires_siblings(installed)
                && ShardName::numbered_suffix(source).is_some())
        {
            return true;
        }
        ShardName::parse(source)
            .zip(ShardName::parse(installed))
            .is_some_and(|(source, local)| (source.part, source.total) == (local.part, local.total))
    }

    pub fn parse(filename: &'a str) -> Option<Self> {
        let (prefix, part, total) = Self::numbered_suffix(filename)?;
        if part.len() != 5 || total.len() != 5 {
            return None;
        }
        Some(Self {
            prefix,
            spelling: &filename[prefix.len() + 1 + part.len()..],
            part: part.parse().ok()?,
            total: total.parse().ok()?,
        })
    }

    fn numbered_suffix(filename: &'a str) -> Option<(&'a str, &'a str, &'a str)> {
        let (stem, extension) = filename.rsplit_once('.')?;
        if !extension.eq_ignore_ascii_case("gguf") {
            return None;
        }
        let (stem, total) = stem.rsplit_once('-')?;
        let (stem, separator) = stem.rsplit_once('-')?;
        if !separator.eq_ignore_ascii_case("of") {
            return None;
        }
        let (prefix, part) = stem.rsplit_once('-')?;
        if [part, total]
            .iter()
            .any(|n| n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()))
        {
            return None;
        }
        Some((prefix, part, total))
    }

    pub fn filename(&self, part: usize) -> String {
        format!("{}-{part:05}-of-{:05}.gguf", self.prefix, self.total)
    }

    pub fn installed_filename(&self, part: usize) -> String {
        format!("{}-{part:05}{}", self.prefix, self.spelling)
    }
}
