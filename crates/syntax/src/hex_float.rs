//! 十六进制浮点字面量的值。

/// 十六进制浮点字面量（已去掉 `0x`，如 `1.8p2`）：尾数 × 2^指数，指数不能省。
///
/// 按目标类型的精度一次舍入（就近，平局取偶，和 javac 一致），不经过中间的浮点运算：尾数很长
/// 或指数很大时中间结果会溢出。太大（javac 报 floating-point number too large）返回 `None`。
/// `precision` 是有效位数，`min_exp` / `max_exp` 是规格化数的最小和最大指数
/// （double：53、-1022、1023，float：24、-126、127）。
pub fn parse_hex_floating(text: &str, precision: u32, min_exp: i32, max_exp: i32) -> Option<f64> {
    let (mantissa, exponent) = text.split_once(['p', 'P'])?;
    let (int, frac) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if int.is_empty() && frac.is_empty() {
        return None;
    }
    let exponent_digits = exponent.strip_prefix(['+', '-']).unwrap_or(exponent);
    if exponent_digits.is_empty() || !exponent_digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    // 写得再大的指数都够用：尾数不是 0 时一定上溢或下溢，是 0 时不影响
    let saturated = if exponent.starts_with('-') {
        -(1_i128 << 100)
    } else {
        1_i128 << 100
    };
    let exponent: i128 = exponent
        .parse()
        .unwrap_or(saturated)
        .clamp(-(1_i128 << 100), 1_i128 << 100);

    // 尾数的有效位（去掉前导 0）
    let mut bits: Vec<bool> = Vec::new();
    for digit in int.chars().chain(frac.chars()) {
        let digit = digit.to_digit(16)?;
        for shift in (0..4).rev() {
            let bit = (digit >> shift) & 1 == 1;
            if bit || !bits.is_empty() {
                bits.push(bit);
            }
        }
    }
    if bits.is_empty() {
        return Some(0.0);
    }
    // 最高位的指数，和最低保留位的指数（次正规数保留的位数更少）
    let top = bits.len() as i128 - 1 + exponent - 4 * frac.len() as i128;
    if top > i128::from(max_exp) {
        return None;
    }
    let ulp =
        (top - i128::from(precision) + 1).max(i128::from(min_exp) - i128::from(precision) + 1);
    let kept = top - ulp + 1;
    if kept < 0 {
        // 不到最小次正规数的一半
        return Some(0.0);
    }
    let kept = kept as usize;
    let mut value = bits
        .iter()
        .take(kept)
        .fold(0_u64, |v, &b| v << 1 | u64::from(b));
    value <<= kept.saturating_sub(bits.len());
    let round = bits.get(kept).copied().unwrap_or(false);
    let sticky = bits.iter().skip(kept + 1).any(|&b| b);
    if round && (sticky || value & 1 == 1) {
        value += 1;
    }
    let ulp = ulp as i32;
    if value != 0 && ulp + (63 - value.leading_zeros() as i32) > max_exp {
        return None;
    }
    // 分两次乘：2^ulp 单独算会在次正规数上下溢成 0，每一步都是精确的
    Some(value as f64 * 2.0_f64.powi(ulp / 2) * 2.0_f64.powi(ulp - ulp / 2))
}
