//! Heuristic token-count estimate.
//!
//! Fallback when the provider has not returned `usage` (first streamed delta,
//! failed-request retry, local preview). Once API usage is available, overwrite
//! with the exact value.

/// Estimate token count for text.
///
/// Empirical BPE ratios:
/// - ASCII ≈ 4 chars / token
/// - CJK ≈ 1 char / token (Chinese often 1–2 tokens per character; use 0.75 token/char)
///
/// Kept cheap on purpose: one char walk, no allocation.
pub fn estimate_tokens(text: &str) -> u32 {
    let mut ascii = 0u32;
    let mut wide = 0u32;
    for ch in text.chars() {
        if ch.is_ascii() { ascii += 1 } else { wide += 1 }
    }
    estimate_tokens_from_counts(ascii, wide)
}

/// 只有字数、没有文本时的同一个估计。
///
/// 存在的理由：请求体那条路算的是**流式编码**——为了估个 token 把几 MB 的字节体
/// 物化出来，正是这次要消掉的东西。计数那一遍顺手把 ASCII / 宽字符分开数，
/// 就够回答"这段前缀有多大"了。公式只留一份，两个入口不会漂。
pub fn estimate_tokens_from_counts(ascii: u32, wide: u32) -> u32 {
    ascii.div_ceil(4) + (wide * 3).div_ceil(4)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_is_zero() {
        assert_eq!(estimate_tokens(""), 0);
    }

    #[test]
    fn ascii_rounds_up_to_one_token() {
        // 1 char is still 1 token, not 0 — otherwise empty turns would undercount to 0
        assert_eq!(estimate_tokens("a"), 1);
    }

    #[test]
    fn ascii_uses_four_chars_per_token() {
        assert_eq!(estimate_tokens("hello world"), 3); // 11 / 4 rounded up
        assert_eq!(estimate_tokens("a".repeat(400).as_str()), 100);
    }

    #[test]
    fn cjk_is_denser_than_ascii() {
        // Same 4 characters: Chinese token count should be far above English
        let cn = estimate_tokens("你好世界");
        let en = estimate_tokens("abcd");
        assert_eq!(cn, 3);
        assert_eq!(en, 1);
        assert!(cn > en);
    }

    #[test]
    fn mixed_text_counts_both() {
        // "hi" (2 ascii) + "你好" (2 wide)
        assert_eq!(estimate_tokens("hi你好"), 1 + 2);
    }

    #[test]
    fn emoji_counts_as_wide() {
        // Non-ASCII counts as wide; emoji is not special-cased (multibyte but bounded)
        assert!(estimate_tokens("🚀") >= 1);
    }

    #[test]
    fn counting_based_estimate_matches_the_text_based_one() {
        // 两个入口必须同值，否则"流式路径估出来的前缀大小"会和别处对不上。
        for text in ["", "a", "hello world", "hi你好", "🚀 混排 text 中文"] {
            let ascii = text.chars().filter(char::is_ascii).count() as u32;
            let wide = text.chars().count() as u32 - ascii;
            assert_eq!(
                estimate_tokens(text),
                estimate_tokens_from_counts(ascii, wide),
                "{text:?}"
            );
        }
    }
}
