use std::borrow::Cow;

// https://github.com/distribution/reference/blob/main/normalize.go#L10-L40
const DEFAULT_DOMAIN: &str = "registry-1.docker.io";
const DEFAULT_PREFIX: &str = "library";
const DEFAULT_TAG: &str = "latest";

#[derive(Debug, Clone, PartialEq)]
pub struct SimpleReference {
    domain: Option<String>,
    path: String,
    tag: Option<String>,
    hash: Option<String>
}

impl SimpleReference {
    pub fn new(address: Option<&str>, path: &str, tag: Option<&str>, hash: Option<&str>) -> Self {
        Self {
            domain: address.map(str::to_owned),
            path: path.to_owned(),
            tag: tag.map(str::to_owned),
            hash: hash.map(str::to_owned),
        }
    }

    pub fn domain(&self) -> &str {
        self.domain.as_deref().unwrap_or(DEFAULT_DOMAIN)
    }

    pub fn path(&self) -> Cow<'_, str> {
        if self.domain.is_none() && !self.path.contains('/') {
            return Cow::Owned(format!("{DEFAULT_PREFIX}/{}", self.path));
        }
        Cow::Borrowed(&self.path)
    }

    pub fn tag(&self) -> &str {
        if let Some(v) = &self.hash { return v; }
        if let Some(v) = &self.tag { return v; }
        DEFAULT_TAG
    }

    pub fn with_hash(self, hash: &str) -> SimpleReference {
        SimpleReference {
            domain: self.domain,
            path: self.path,
            tag: self.tag,
            hash: Some(hash.to_string())
        }
    }

    // grammar: https://github.com/distribution/reference/blob/v0.6.0/reference.go#L4-L26
    pub fn parse(value: &str) -> SimpleReference {
        let (rest, hash) = match value.split_once('@') {
            Some((rest, hash)) => (rest, Some(hash.to_string())),
            None => (value, None),
        };

        // the first component is an domain only if it looks like a host
        // https://github.com/distribution/reference/blob/v0.6.0/normalize.go#L146
        let (domain, rest) = match rest.split_once('/') {
            Some((first, remainder)) if first.contains('.') || first.contains(':') || first == "localhost" => (Some(first.to_string()), remainder),
            _ => (None, rest),
        };

        let name_start = rest.rfind('/').map_or(0, |i| i + 1);
        let (path, tag) = match rest[name_start..].rfind(':') {
            Some(i) => {
                let i = name_start + i;
                (rest[..i].to_string(), Some(rest[i + 1..].to_string()))
            }
            None => (rest.to_string(), None),
        };

        SimpleReference { domain, path, tag, hash }
    }

    pub fn to_string(&self) -> String {
        let mut string = String::new();

        if let Some(address) = &self.domain {
            string.push_str(address);
            string.push_str("/");
        }
        string.push_str(&self.path);
        if let Some(tag) = &self.tag {
            string.push_str(":");
            string.push_str(tag);
        }
        else if let Some(hash) = &self.hash {
            string.push_str("@");
            string.push_str(hash);
        }

        string.to_string()
    }
}
