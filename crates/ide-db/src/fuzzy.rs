//! 模糊匹配打分：子序列匹配 + 驼峰 / 词首 / 连续命中加分。
//!
//! 用于符号搜索和补全排序。分数越高越好；不匹配返回 `None`。

/// `query` 是否按顺序出现在 `candidate` 里；匹配时给出分数。
/// 大小写规则：查询里的小写字母不区分大小写，大写字母必须匹配大写（"智能大小写"）。
pub fn fuzzy_score(query: &str, candidate: &str) -> Option<i32> {
    let mut query = query.chars();
    let Some(mut q) = query.next() else {
        return Some(0);
    };

    let mut score = 0i32;
    let mut prev_matched = false;
    let mut previous = None;
    let mut skipped = 0;
    let mut chars = candidate.chars();

    // 顺序匹配只需要前一个字符；不要给每个候选都分配两份字符数组。
    while let Some(c) = chars.next() {
        let prev = previous.replace(c);
        if !matches_char(q, c) {
            prev_matched = false;
            skipped += 1;
            continue;
        }
        if prev.is_none() {
            score += 40;
        }
        let at_word_start = prev.is_none_or(|p| {
            matches!(p, '_' | '$' | '.' | '/')
                || (c.is_uppercase() && !p.is_uppercase())
                || (c.is_ascii_digit() != p.is_ascii_digit())
        });
        score += 10;
        if at_word_start {
            score += 20;
        }
        if prev_matched {
            score += 15;
        }
        if c == q {
            score += 2;
        }
        prev_matched = true;
        let Some(next) = query.next() else {
            // 完全匹配、短候选优先，按字符数而不是字节数扣分。
            skipped += chars.count();
            return Some(if skipped == 0 {
                score + 60
            } else {
                score - skipped.min(40) as i32
            });
        };
        q = next;
    }
    None
}

fn matches_char(q: char, c: char) -> bool {
    if q.is_ascii() && c.is_ascii() {
        c == q || c.to_ascii_lowercase() == q
    } else {
        c == q || (!q.is_uppercase() && c.to_lowercase().eq(q.to_lowercase()))
    }
}

/// 补全用的前缀匹配：`prefix` 为空时全部匹配。
pub fn matches_prefix(prefix: &str, candidate: &str) -> bool {
    let mut chars = candidate.chars();
    prefix.chars().all(|q| chars.any(|c| matches_char(q, c)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subsequence_and_ranking() {
        assert!(fuzzy_score("asl", "ArrayList").is_none());
        let exact = fuzzy_score("List", "List").unwrap();
        let prefix = fuzzy_score("List", "ListIterator").unwrap();
        let inner = fuzzy_score("List", "ArrayList").unwrap();
        assert!(exact > prefix && prefix > inner);
    }

    #[test]
    fn scores_count_characters_and_keep_smart_case() {
        assert_eq!(fuzzy_score("a", "a"), Some(132));
        assert_eq!(fuzzy_score("ab", "aB"), Some(177));
        assert_eq!(fuzzy_score("é", "_É水"), Some(28));
        assert_eq!(fuzzy_score("a2", "ab2"), Some(103));
        assert_eq!(fuzzy_score("k", "K"), Some(130));
        assert_eq!(fuzzy_score("K", "K"), None);
        for query in ["", "é", "É", "k", "K", "a2", "ab", "A", "éB"] {
            for candidate in ["", "K", "aB", "ab2", "_É水", "aéβB", "École", "école"] {
                assert_eq!(
                    matches_prefix(query, candidate),
                    fuzzy_score(query, candidate).is_some()
                );
            }
        }
    }

    #[test]
    fn camel_humps() {
        let humps = fuzzy_score("NPE", "NullPointerException").unwrap();
        assert!(humps > 0);
        assert!(
            fuzzy_score("NPE", "nullpointerexception").is_none(),
            "大写字母必须匹配大写"
        );
        assert!(fuzzy_score("npe", "NullPointerException").is_some());
        let scattered = fuzzy_score("npe", "inputProcessEvent").unwrap();
        assert!(fuzzy_score("npe", "NullPointerException").unwrap() > scattered);
    }
}
