pub struct ShardName<'a> {
    pub prefix: &'a str,
    pub part: usize,
    pub total: usize,
    extension: &'a str,
}

impl<'a> ShardName<'a> {
    pub fn model_stem(filename: &'a str) -> Option<&'a str> {
        let (stem, extension) = filename.rsplit_once('.')?;
        extension
            .eq_ignore_ascii_case("gguf")
            .then(|| Self::numbered_suffix(filename).map_or(stem, |(prefix, _, _, _)| prefix))
    }

    pub fn requires_siblings(filename: &'a str) -> bool {
        let Some((_, part, total, _)) = Self::numbered_suffix(filename) else {
            return false;
        };
        part.trim_start_matches('0') != "1" || total.trim_start_matches('0') != "1"
    }

    pub fn parse(filename: &'a str) -> Option<Self> {
        let (prefix, part, total, extension) = Self::numbered_suffix(filename)?;
        if part.len() != 5 || total.len() != 5 {
            return None;
        }
        Some(Self {
            prefix,
            part: part.parse().ok()?,
            total: total.parse().ok()?,
            extension,
        })
    }

    fn numbered_suffix(filename: &'a str) -> Option<(&'a str, &'a str, &'a str, &'a str)> {
        let (stem, extension) = filename.rsplit_once('.')?;
        if !extension.eq_ignore_ascii_case("gguf") {
            return None;
        }
        let (stem, total) = stem.rsplit_once("-of-")?;
        let (prefix, part) = stem.rsplit_once('-')?;
        if [part, total]
            .iter()
            .any(|n| n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()))
        {
            return None;
        }
        Some((prefix, part, total, extension))
    }

    pub fn filename(&self, part: usize) -> String {
        format!(
            "{}-{part:05}-of-{:05}.{}",
            self.prefix, self.total, self.extension
        )
    }
}
