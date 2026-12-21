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
///
/// 输入按顺序拆成几段，每段是候选里从一个词首（开头、驼峰的大写字母、`_` `$` 之后、
/// 数字和字母的交界）开始的一串连续字符，例如 `toStr` 匹配 `toString`、`NPE` 和 `nuPoEx`
/// 匹配 `NullPointerException`、`List` 匹配 `ArrayList`。不接受零散的子序列：
/// `sout` 不匹配 `ClassNotFoundException`，`equ` 不匹配 `requireNonNull`。
pub fn matches_prefix(prefix: &str, candidate: &str) -> bool {
    if prefix.is_empty() {
        return true;
    }
    if prefix.is_ascii() && candidate.len() <= 64 && candidate.is_ascii() {
        return matches_ascii_prefix(prefix.as_bytes(), candidate.as_bytes());
    }
    matches_prefix_unicode(prefix, candidate)
}

fn matches_ascii_prefix(prefix: &[u8], candidate: &[u8]) -> bool {
    if prefix.is_empty() {
        return true;
    }
    if prefix.len() > candidate.len() {
        return false;
    }
    let same = |q: u8, c: u8| c == q || c.to_ascii_lowercase() == q;
    if prefix.iter().zip(candidate).all(|(&q, &c)| same(q, c)) {
        return true;
    }

    // Positions represent the character just matched, not the position
    // after it. Starting a new segment is allowed at any word start after
    // the earliest previous match; continuing a segment uses the next bit.
    let mut starts = 1u64;
    for (i, pair) in candidate.windows(2).enumerate() {
        let [prev, c] = [pair[0], pair[1]];
        if matches!(prev, b'_' | b'$' | b'.' | b'/')
            || (c.is_ascii_uppercase() && !prev.is_ascii_uppercase())
            || (c.is_ascii_digit() != prev.is_ascii_digit())
        {
            starts |= 1u64 << (i + 1);
        }
    }
    let valid = if candidate.len() == 64 {
        u64::MAX
    } else {
        (1u64 << candidate.len()) - 1
    };
    let mut allowed = starts;
    for (i, &q) in prefix.iter().enumerate() {
        let mut positions = allowed;
        let mut matched = 0u64;
        while positions != 0 {
            let pos = positions.trailing_zeros() as usize;
            positions &= positions - 1;
            if same(q, candidate[pos]) {
                matched |= 1u64 << pos;
            }
        }
        if matched == 0 {
            return false;
        }
        if i + 1 == prefix.len() {
            return true;
        }
        let next = matched << 1;
        // No longer candidate character follows the final position.
        if next == 0 {
            return false;
        }
        // Mask the next positions so they cannot index past the end.
        allowed = (next & valid) | (starts & (u64::MAX << next.trailing_zeros()));
    }
    false
}

fn matches_prefix_unicode(prefix: &str, candidate: &str) -> bool {
    // 绝大多数候选是整段前缀匹配或第一个字符就对不上：不用分配
    let mut rest = candidate.chars();
    if prefix
        .chars()
        .all(|q| rest.next().is_some_and(|c| matches_char(q, c)))
    {
        return true;
    }
    let chars: Vec<char> = candidate.chars().collect();
    let starts: Vec<bool> = (0..chars.len())
        .map(|i| i == 0 || is_word_start(chars[i - 1], chars[i]))
        .collect();
    // `reached[i]`：已经输入的部分匹配到候选的第 `i` 个字符之前
    let mut reached = vec![false; chars.len() + 1];
    reached[0] = true;
    let mut first = true;
    for q in prefix.chars() {
        let mut next = vec![false; chars.len() + 1];
        // 最靠前的停留点之后的任何词首都可以开始新的一段
        let mut can_jump = false;
        for i in 0..chars.len() {
            can_jump |= reached[i];
            if !matches_char(q, chars[i]) {
                continue;
            }
            // 接着上一段连续匹配（第一个字符前面没有上一段）
            let continues = !first && reached[i];
            if continues || (can_jump && starts[i]) {
                next[i + 1] = true;
            }
        }
        if !next.contains(&true) {
            return false;
        }
        reached = next;
        first = false;
    }
    true
}

fn is_word_start(prev: char, c: char) -> bool {
    matches!(prev, '_' | '$' | '.' | '/')
        || (c.is_uppercase() && !prev.is_uppercase())
        || (c.is_ascii_digit() != prev.is_ascii_digit())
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
                // 补全的匹配比打分严：匹配上的一定能打分
                if matches_prefix(query, candidate) {
                    assert!(
                        fuzzy_score(query, candidate).is_some(),
                        "{query} {candidate}"
                    );
                }
            }
        }
    }

    #[test]
    fn completion_matches_word_starts() {
        for (query, candidate) in [
            ("toStr", "toString"),
            ("equ", "equals"),
            ("equ", "equalsIgnoreCase"),
            ("ArrayL", "ArrayList"),
            ("NPE", "NullPointerException"),
            ("npe", "NullPointerException"),
            ("nuPoEx", "NullPointerException"),
            ("nullpo", "NullPointerException"),
            ("List", "ArrayList"),
            ("val", "MAX_VALUE"),
            ("mv", "MAX_VALUE"),
            ("gOD", "getOrDefault"),
            ("god", "getOrDefault"),
            ("utf8", "UTF_8"),
            ("b64", "Base64"),
            ("é", "École"),
        ] {
            assert!(
                matches_prefix(query, candidate),
                "{query} should match {candidate}"
            );
        }
        for (query, candidate) in [
            ("sout", "ClassNotFoundException"),
            ("sout", "IllegalMonitorStateException"),
            ("equ", "requireNonNull"),
            ("toStr", "getOriginalTargetString"),
            ("ArrayL", "ArrayIndexOutOfBoundsException"),
            ("rr", "ArrayList"),
            ("NPE", "nullpointerexception"),
            ("ist", "ArrayList"),
        ] {
            assert!(
                !matches_prefix(query, candidate),
                "{query} should not match {candidate}"
            );
        }
    }

    #[test]
    fn ascii_prefix_bitset_matches_character_dp() {
        let alphabet = b"abAB19_$./";
        let mut rng = 0x1234_5678_89ab_cdefu64;
        let mut next = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        for _ in 0..20_000 {
            let candidate_len = (next() % 68) as usize;
            let query_len = (next() % 18) as usize;
            let candidate: String = (0..candidate_len)
                .map(|_| alphabet[next() as usize % alphabet.len()] as char)
                .collect();
            let query: String = (0..query_len)
                .map(|_| alphabet[next() as usize % alphabet.len()] as char)
                .collect();
            assert_eq!(
                matches_prefix(&query, &candidate),
                matches_prefix_unicode(&query, &candidate),
                "{query:?} {candidate:?}"
            );
        }
        let candidate = format!("{}Z", "a".repeat(63));
        for query in ["Z", "Za", "aZ", "aZZ", "", "A"] {
            assert_eq!(
                matches_prefix(query, &candidate),
                matches_prefix_unicode(query, &candidate),
                "{query}"
            );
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
