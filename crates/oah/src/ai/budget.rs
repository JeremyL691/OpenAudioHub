use serde_json::Value;

pub(crate) const UNKNOWN_CONTEXT_TOKENS: usize = 8_000;

pub(crate) fn context(provider: &super::Provider, model: &str) -> usize {
    provider
        .capability(model, false)
        .context_window
        .unwrap_or(UNKNOWN_CONTEXT_TOKENS)
}

fn weight(c: char) -> usize {
    if c as u32 >= 0x2e80 { 4 } else { 1 }
}

pub(crate) fn tokens_of(text: &str) -> usize {
    text.chars().map(weight).sum::<usize>().div_ceil(4).max(1)
}

pub(crate) fn estimate_tokens(messages: &Value) -> usize {
    tokens_of(&messages.to_string()) + 16
}

pub(crate) fn split(text: &str, limit: usize) -> Vec<&str> {
    if text.is_empty() {
        return vec![text];
    }
    let limit = limit.max(1) * 4;
    let mut pieces = Vec::new();
    let mut start = 0;
    let mut used = 0;
    for (index, ch) in text.char_indices() {
        if used + weight(ch) > limit {
            pieces.push(&text[start..index]);
            start = index;
            used = 0;
        }
        used += weight(ch);
    }
    pieces.push(&text[start..]);
    pieces
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_splits_keep_multibyte_text_within_budget() {
        let input = "one 中文两句 and more";
        let parts = split(input, 3);
        assert_eq!(parts.concat(), input);
        assert!(parts.iter().all(|part| tokens_of(part) <= 3));
    }
}
