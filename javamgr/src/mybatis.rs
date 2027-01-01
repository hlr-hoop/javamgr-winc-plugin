//! 把 MyBatis 打印的 `==>  Preparing: ...` / `==> Parameters: ...` 日志还原成可直接执行的 SQL。
//! 纯函数实现，不访问数据库，供面板「数据库查询」区解析与复制使用。

/// 一次日志解析的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSql {
    /// 完整 SQL（多组 Preparing/Parameters 时以 `;\n\n` 连接）。
    pub sql: String,
    /// 还原出的语句条数。
    pub statement_count: usize,
    /// 解析出的参数总个数。
    pub param_count: usize,
    /// 代入的 `?` 占位符总个数。
    pub used_count: usize,
    /// 非阻断告警（如参数个数与 `?` 不一致、参数段有未识别尾部）。
    pub warnings: Vec<String>,
}

struct RawBlock {
    sql: String,
    params_raw: Option<String>,
    /// 参数值跨行时额外拼接的续行数（防止日志残缺时无限吞并后面的普通日志）。
    extra_param_lines: usize,
}

/// 解析日志文本（支持整段日志里混有普通日志行、时间戳前缀，以及多组 SQL 日志）。
pub fn parse_log(input: &str) -> Result<ParsedSql, String> {
    if input.trim().is_empty() {
        return Err("请先粘贴 MyBatis 日志（包含 ==>  Preparing: 和 ==> Parameters: 两行）".to_owned());
    }
    let mut blocks: Vec<RawBlock> = Vec::new();
    let mut current: Option<RawBlock> = None;

    for line in input.lines() {
        if let Some(idx) = preparing_pos(line) {
            if let Some(block) = current.take() {
                blocks.push(block);
            }
            let sql = line[idx + "Preparing:".len()..].trim().to_owned();
            current = Some(RawBlock { sql, params_raw: None, extra_param_lines: 0 });
            continue;
        }
        let Some(block) = current.as_mut() else {
            continue;
        };
        if let Some(raw) = block.params_raw.as_mut() {
            // 参数值（通常是 String）本身含换行时，Parameters 行会在第一行断开。
            // 只要已收集的参数段还没闭合到完整的 `(类型)` 后缀，就继续用换行拼接后续行；
            // 遇到新的 ==> / <== 日志事件或常见时间戳日志头则停止，避免吞掉无关日志。
            if !params_complete(raw)
                && block.extra_param_lines < 64
                && !line.contains("==>")
                && !line.contains("<==")
                && !looks_like_log_header(line)
            {
                if raw.trim().is_empty() {
                    raw.clear();
                    raw.push_str(line.trim());
                } else {
                    raw.push('\n');
                    raw.push_str(line.trim_end_matches('\r'));
                }
                block.extra_param_lines += 1;
            }
            continue;
        }
        if let Some(idx) = parameters_pos(line) {
            block.params_raw = Some(line[idx + "Parameters:".len()..].trim().to_owned());
        } else if is_sql_continuation(line) {
            if !block.sql.is_empty() {
                block.sql.push(' ');
            }
            block.sql.push_str(line.trim());
        }
    }
    if let Some(block) = current.take() {
        blocks.push(block);
    }

    if blocks.is_empty() {
        return Err("未找到 `Preparing:` 行，请确认粘贴的是 MyBatis SQL 日志".to_owned());
    }

    let mut statements = Vec::with_capacity(blocks.len());
    let mut warnings = Vec::new();
    let mut param_count = 0usize;
    let mut used_count = 0usize;

    for (i, block) in blocks.iter().enumerate() {
        let has_params_line = block.params_raw.is_some();
        let params = match &block.params_raw {
            Some(raw) => parse_parameters(raw),
            None => Vec::new(),
        };
        let (out_sql, used, total_q) = substitute(&block.sql, &params);
        if !has_params_line && total_q > 0 {
            warnings.push(format!(
                "第 {} 条 SQL 有未匹配的 `?` 占位符，但未找到对应的 Parameters 行",
                i + 1
            ));
        }
        param_count += params.len();
        used_count += used;
        if used < total_q {
            warnings.push(format!(
                "第 {} 条 SQL 有 {total_q} 个 `?` 占位符，但只代入 {used} 个参数，剩余 `?` 已保留",
                i + 1
            ));
        } else if params.len() > used {
            warnings.push(format!(
                "第 {} 条 SQL 解析出 {} 个参数，但 SQL 里只有 {used} 个 `?`，多余参数已忽略",
                i + 1,
                params.len()
            ));
        }
        let cleaned = out_sql.trim();
        if !cleaned.is_empty() {
            statements.push(cleaned.to_owned());
        }
    }

    if statements.is_empty() {
        return Err("解析到的 SQL 为空".to_owned());
    }
    let sql = if statements.len() == 1 {
        statements[0].clone()
    } else {
        statements
            .iter()
            .map(|s| s.trim_end_matches(';').trim_end())
            .collect::<Vec<_>>()
            .join(";\n\n")
    };

    Ok(ParsedSql {
        sql,
        statement_count: statements.len(),
        param_count,
        used_count,
        warnings,
    })
}

fn preparing_pos(line: &str) -> Option<usize> {
    if let Some(arrow) = line.find("==>") {
        let rest = &line[arrow + 3..];
        if let Some(off) = rest.find("Preparing:") {
            return Some(arrow + 3 + off);
        }
    }
    line.find("Preparing:")
}

fn parameters_pos(line: &str) -> Option<usize> {
    if let Some(arrow) = line.find("==>")
        && let Some(off) = line[arrow + 3..].find("Parameters:")
    {
        return Some(arrow + 3 + off);
    }
    let trimmed = line.trim_start();
    trimmed.starts_with("Parameters:").then(|| line.len() - trimmed.len())
}

fn looks_like_log_header(line: &str) -> bool {
    let t = line.trim_start();
    let bytes = t.as_bytes();
    if bytes.len() >= 19
        && bytes[0].is_ascii_digit()
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && (bytes[10] == b' ' || bytes[10] == b'T')
        && bytes[13] == b':'
    {
        return true;
    }
    t.starts_with("[20") && t.len() > 24 && t.as_bytes().get(13) == Some(&b':')
}

/// Preparing 与 Parameters 之间夹着的非标记行，仅当不像新的日志行时视为 SQL 折行续行。
fn is_sql_continuation(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty() || t.contains("==>") || t.contains("<==") || t.contains("Preparing:") {
        return false;
    }
    // 形如 2026-01-01 12:00:00 或 [2026-01-01 ...] 的常见日志前缀不拼进 SQL。
    let bytes = t.as_bytes();
    let date_like = bytes.len() >= 10
        && bytes[0].is_ascii_digit()
        && bytes[4] == b'-'
        && bytes[7] == b'-';
    !(date_like || t.starts_with("[202") || t.starts_with("DEBUG") || t.starts_with("INFO"))
}

/// 把 `1(Integer), 张三(String), a,b(String)` 解析为 `(值, 类型名)` 列表。
fn parse_parameters(raw: &str) -> Vec<(String, String)> {
    let (out, _) = scan_parameters(raw);
    out
}

/// 判断已收集的参数文本是否已闭合到完整的参数列表（最后一个参数以 `(类型)` 结束且无残余内容）。
fn params_complete(raw: &str) -> bool {
    let s = raw.trim();
    if s.eq_ignore_ascii_case("(no parameters)") || s.eq_ignore_ascii_case("none") {
        return true;
    }
    // `==> Parameters:` 后可能直接换行、参数写在下一行，此时首段为空不代表参数已结束。
    if s.is_empty() {
        return false;
    }
    let (_, last_after) = scan_parameters(s);
    last_after > 0 && s[last_after..].trim().is_empty()
}

/// 扫描 `(值, 类型名)` 列表，返回解析出的参数和最后一个类型右括号之后的位置（未匹配到参数时为 0）。
fn scan_parameters(raw: &str) -> (Vec<(String, String)>, usize) {
    let s = raw.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("(no parameters)") || s.eq_ignore_ascii_case("none") {
        return (Vec::new(), s.len());
    }
    let bytes = s.as_bytes();
    let mut out = Vec::new();
    let mut pos = 0usize;
    let mut last_after = 0usize;
    while pos < bytes.len() {
        while pos < bytes.len() && (bytes[pos].is_ascii_whitespace() || bytes[pos] == b',') {
            pos += 1;
        }
        if pos >= bytes.len() {
            break;
        }
        let start = pos;
        let mut i = start;
        let mut found = None;
        while i < bytes.len() {
            if bytes[i] != b'(' {
                i += 1;
                continue;
            }
            // 找与这个 `(` 配对的 `)`（允许值里出现括号，包括跨行值里的括号）。
            let mut depth = 1usize;
            let mut j = i + 1;
            while j < bytes.len() && depth > 0 {
                match bytes[j] {
                    b'(' => depth += 1,
                    b')' => depth -= 1,
                    _ => {}
                }
                j += 1;
            }
            if depth != 0 {
                break;
            }
            let close = j - 1;
            let ty = s[i + 1..close].trim();
            let mut after = close + 1;
            while after < bytes.len() && bytes[after] == b' ' {
                after += 1;
            }
            if (after == bytes.len() || bytes[after] == b',') && is_type_name(ty) {
                found = Some((after, ty.to_owned()));
                break;
            }
            i += 1;
        }
        let Some((after, ty)) = found else {
            break;
        };
        // 起点已跳过空白和分隔逗号，终点精确落在类型左括号 `(`：值内部与末尾的空白/换行原样保留。
        out_push(&mut out, &s[start..i], &ty);
        pos = after;
        last_after = after;
    }
    (out, last_after)
}

fn out_push(out: &mut Vec<(String, String)>, value: &str, ty: &str) {
    out.push((value.to_owned(), ty.to_owned()));
}

fn is_type_name(s: &str) -> bool {
    if s.is_empty() || s.contains(char::is_whitespace) {
        return false;
    }
    // 去掉数组后缀（如 String[] / int[] / byte[]）后校验基类型名。
    let base = s.strip_suffix("[]").unwrap_or(s);
    if matches!(
        base,
        "byte" | "int" | "long" | "short" | "char" | "boolean" | "float" | "double"
    ) {
        return true;
    }
    // MyBatis 打印 getSimpleName()（首字母大写或 $），部分拦截器打印全限定类名
    // （如 java.sql.Timestamp / java.time.LocalDateTime），末段类名大写开头即可。
    let simple = base.rsplit('.').next().unwrap_or(base);
    let b = simple.as_bytes();
    if b.is_empty() || !(b[0].is_ascii_uppercase() || b[0] == b'$') {
        return false;
    }
    base.bytes()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'$'))
}

fn simple_type(ty: &str) -> &str {
    let base = ty.trim();
    let no_arr = base.strip_suffix("[]").unwrap_or(base);
    no_arr.rsplit('.').next().unwrap_or(no_arr)
}

fn is_numeric_type(ty: &str) -> bool {
    matches!(
        simple_type(ty),
        "Integer"
            | "Int"
            | "Long"
            | "Short"
            | "Byte"
            | "BigDecimal"
            | "BigInteger"
            | "Double"
            | "Float"
            | "Number"
            | "AtomicInteger"
            | "AtomicLong"
            | "INT"
            | "INTEGER"
            | "BIGINT"
            | "SMALLINT"
            | "TINYINT"
            | "NUMERIC"
            | "DECIMAL"
            | "DOUBLE"
            | "FLOAT"
            | "REAL"
    )
}

fn is_jdbc_string_type(ty: &str) -> bool {
    matches!(
        simple_type(ty),
        "VARCHAR" | "CHAR" | "NVARCHAR" | "NCHAR" | "LONGVARCHAR" | "CHARACTER" | "CLOB"
    )
}

fn is_numeric_literal(v: &str) -> bool {
    let bytes = v.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    let mut i = 0;
    if bytes[i] == b'-' || bytes[i] == b'+' {
        i += 1;
    }
    let mut digits = 0usize;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
        digits += 1;
    }
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
            digits += 1;
        }
    }
    if digits == 0 {
        return false;
    }
    if i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
        i += 1;
        if i < bytes.len() && (bytes[i] == b'-' || bytes[i] == b'+') {
            i += 1;
        }
        let exp_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == exp_start {
            return false;
        }
    }
    i == bytes.len()
}

fn is_temporal_type(ty: &str) -> bool {
    matches!(
        simple_type(ty),
        "Date"
            | "LocalDate"
            | "LocalDateTime"
            | "LocalTime"
            | "Timestamp"
            | "TIMESTAMP"
            | "DATE"
            | "TIME"
            | "Time"
            | "OffsetDateTime"
            | "OffsetTime"
            | "ZonedDateTime"
            | "Instant"
    )
}

fn quote_sql_string(v: &str) -> String {
    format!("'{}'", v.replace('\'', "''"))
}

fn sql_literal(value: &str, ty: &str) -> String {
    if value == "null" {
        return "NULL".to_owned();
    }
    if is_numeric_type(ty) {
        if is_numeric_literal(value) {
            return value.to_owned();
        }
        return quote_sql_string(value);
    }
    if matches!(simple_type(ty), "Boolean" | "Bool" | "BOOLEAN" | "BIT") {
        if value.eq_ignore_ascii_case("true") {
            return "TRUE".to_owned();
        }
        if value.eq_ignore_ascii_case("false") {
            return "FALSE".to_owned();
        }
        return quote_sql_string(value);
    }
    if is_temporal_type(ty) {
        return quote_sql_string(value.trim_matches('\''));
    }
    if ty.trim() == "byte[]" && value.starts_with("0x") {
        return value.to_owned();
    }
    // JDBC 风格日志（如部分拦截器打印 VARCHAR 时自带引号）避免重复包引号。
    if is_jdbc_string_type(ty) && value.len() >= 2 && value.starts_with('\'') && value.ends_with('\'') {
        return quote_sql_string(&value[1..value.len() - 1]);
    }
    quote_sql_string(value)
}

/// 替换 SQL 中未处于引号 / 注释内的 `?`；返回 `(替换后 SQL, 已用参数数, 占位符总数)`。
fn substitute(sql: &str, params: &[(String, String)]) -> (String, usize, usize) {
    let bytes = sql.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() + params.len() * 8);
    let mut i = 0usize;
    let mut used = 0usize;
    let mut total_q = 0usize;

    enum State {
        Normal,
        Single,
        Double,
        Backtick,
        LineComment,
        BlockComment,
    }
    let mut state = State::Normal;

    while i < bytes.len() {
        let b = bytes[i];
        match state {
            State::Normal => match b {
                b'\'' => {
                    out.push(b);
                    i += 1;
                    state = State::Single;
                }
                b'"' => {
                    out.push(b);
                    i += 1;
                    state = State::Double;
                }
                b'`' => {
                    out.push(b);
                    i += 1;
                    state = State::Backtick;
                }
                b'-' if i + 1 < bytes.len()
                    && bytes[i + 1] == b'-'
                    && (i + 2 == bytes.len() || bytes[i + 2].is_ascii_whitespace()) =>
                {
                    out.extend_from_slice(&bytes[i..i + 2]);
                    i += 2;
                    state = State::LineComment;
                }
                b'#' if i == 0 || bytes[i - 1].is_ascii_whitespace() => {
                    out.push(b);
                    i += 1;
                    state = State::LineComment;
                }
                b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'*' => {
                    out.extend_from_slice(&bytes[i..i + 2]);
                    i += 2;
                    state = State::BlockComment;
                }
                b'?' => {
                    total_q += 1;
                    if let Some((value, ty)) = params.get(used) {
                        out.extend_from_slice(sql_literal(value, ty).as_bytes());
                        used += 1;
                    } else {
                        out.push(b);
                    }
                    i += 1;
                }
                _ => {
                    out.push(b);
                    i += 1;
                }
            },
            State::Single => {
                out.push(b);
                i += 1;
                if b == b'\\' && i < bytes.len() {
                    out.push(bytes[i]);
                    i += 1;
                } else if b == b'\'' {
                    if i < bytes.len() && bytes[i] == b'\'' {
                        out.push(bytes[i]);
                        i += 1;
                    } else {
                        state = State::Normal;
                    }
                }
            }
            State::Double => {
                out.push(b);
                i += 1;
                if b == b'\\' && i < bytes.len() {
                    out.push(bytes[i]);
                    i += 1;
                } else if b == b'"' {
                    if i < bytes.len() && bytes[i] == b'"' {
                        out.push(bytes[i]);
                        i += 1;
                    } else {
                        state = State::Normal;
                    }
                }
            }
            State::Backtick => {
                out.push(b);
                i += 1;
                if b == b'`' {
                    state = State::Normal;
                }
            }
            State::LineComment => {
                out.push(b);
                i += 1;
                if b == b'\n' {
                    state = State::Normal;
                }
            }
            State::BlockComment => {
                if b == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                    out.extend_from_slice(&bytes[i..i + 2]);
                    i += 2;
                    state = State::Normal;
                } else {
                    out.push(b);
                    i += 1;
                }
            }
        }
    }
    (String::from_utf8(out).unwrap_or_default(), used, total_q)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_int_param_basic_example() {
        let input = "==>  Preparing: SELECT id,name,age,email FROM user WHERE id=?\n==> Parameters: 1(Integer)";
        let r = parse_log(input).unwrap();
        assert_eq!(r.sql, "SELECT id,name,age,email FROM user WHERE id=1");
        assert_eq!(r.statement_count, 1);
        assert_eq!(r.param_count, 1);
        assert_eq!(r.used_count, 1);
        assert!(r.warnings.is_empty());
    }

    #[test]
    fn multiple_types_strings_and_escapes() {
        let input = "2026-01-01 10:00:00.123 [http-1] DEBUG com.x.UserMapper.find : ==>  Preparing: SELECT * FROM user WHERE name=? AND age>=? AND active=? AND created_at>? AND nick=?\n\
                     ==> Parameters: O'Reilly, Jack(String), -18(Integer), false(Boolean), 2026-01-01 08:30:00.0(Timestamp), null(Object)";
        let r = parse_log(input).unwrap();
        assert_eq!(
            r.sql,
            "SELECT * FROM user WHERE name='O''Reilly, Jack' AND age>=-18 AND active=FALSE AND created_at>'2026-01-01 08:30:00.0' AND nick=NULL"
        );
        assert_eq!(r.param_count, 5);
    }

    #[test]
    fn string_value_containing_parens_and_commas() {
        let raw = "a(b), c(String), 42(Integer), byte[](byte[])";
        let params = parse_parameters(raw);
        assert_eq!(params.len(), 3);
        assert_eq!(params[0], ("a(b), c".to_owned(), "String".to_owned()));
        assert_eq!(params[1], ("42".to_owned(), "Integer".to_owned()));
    }

    #[test]
    fn question_marks_in_quotes_and_comments_are_untouched() {
        let input = "==> Preparing: SELECT '?' AS q, \"?\" AS d, `?` AS b, val FROM t WHERE note = '?''?' AND id = ? /* ? 块注释 */ AND j = ? -- 尾注释 ?\n==> Parameters: 7(Long), 张三(String)";
        let r = parse_log(input).unwrap();
        assert!(r.sql.contains("'?' AS q"));
        assert!(r.sql.contains("`?` AS b"));
        assert!(r.sql.contains("-- 尾注释 ?"));
        assert!(r.sql.contains("'?''?'"));
        assert!(r.sql.contains("/* ? 块注释 */"));
        assert!(r.sql.contains("id = 7"));
        assert!(r.sql.contains("j = '张三'"));
        assert_eq!(r.used_count, 2);
    }

    #[test]
    fn multi_statement_blocks_and_no_param_sql() {
        let input = "==> Preparing: SELECT a FROM t1 WHERE id=?\n==> Parameters: 10(Integer)\n\
                     some unrelated log line\n\
                     ==> Preparing: DELETE FROM t2 WHERE name=? AND code=?\n==> Parameters: a,b(String), XY(String)\n\
                     ==> Preparing: SELECT 1 FROM dual";
        let r = parse_log(input).unwrap();
        assert_eq!(r.statement_count, 3);
        assert_eq!(
            r.sql,
            "SELECT a FROM t1 WHERE id=10;\n\nDELETE FROM t2 WHERE name='a,b' AND code='XY';\n\nSELECT 1 FROM dual"
        );
    }

    #[test]
    fn multiline_preparing_is_joined() {
        let input = "==> Preparing: SELECT id, name\nFROM user\nWHERE id = ?\n==> Parameters: 99(Long)";
        let r = parse_log(input).unwrap();
        assert_eq!(r.sql, "SELECT id, name FROM user WHERE id = 99");
    }

    #[test]
    fn mismatch_warns_and_keeps_leftover_placeholder() {
        let r = parse_log("==> Preparing: SELECT * FROM t WHERE a=? AND b=?\n==> Parameters: 1(Integer)").unwrap();
        assert_eq!(r.sql, "SELECT * FROM t WHERE a=1 AND b=?");
        assert_eq!(r.warnings.len(), 1);
        assert!(r.warnings[0].contains("保留"));
    }


    #[test]
    fn all_common_java_and_jdbc_types() {
        let input = "==> Preparing: UPDATE t SET a=?, b=?, c=?, d=?, e=?, f=?, g=?, h=?, i=?, j=?, k=?, l=?, m=?, n=?, o=?, p=?, q=? \n\
                     ==> Parameters: 9223372036854775807(Long), 3.14159(BigDecimal), -2.5E-4(Double), true(Boolean), 2026-12-31(LocalDate), 2026-12-31 23:59:59.123(Timestamp), 10:30:15(LocalTime), 2026-12-31(LocalDate), order-2026-01(UUID), PAID(OrderStatus), M(Character), null(VARCHAR), 42(BIGINT), true(BOOLEAN), 'JDBC自带引号'(VARCHAR), [B@1234(byte[]), 普通文本(String)";
        let r = parse_log(input).unwrap();
        assert!(r.warnings.is_empty(), "不应有告警: {:?}", r.warnings);
        let expected = "UPDATE t SET a=9223372036854775807, b=3.14159, c=-2.5E-4, d=TRUE, e='2026-12-31', f='2026-12-31 23:59:59.123', g='10:30:15', h='2026-12-31', i='order-2026-01', j='PAID', k='M', l=NULL, m=42, n=TRUE, o='JDBC自带引号', p='[B@1234', q='普通文本'";
        assert_eq!(r.sql, expected);
    }


    #[test]
    fn no_param_sql_without_parameters_line_has_no_warning() {
        let r = parse_log("==> Preparing: SELECT 1 FROM dual").unwrap();
        assert_eq!(r.sql, "SELECT 1 FROM dual");
        assert!(r.warnings.is_empty(), "不应误报缺参数行告警: {:?}", r.warnings);
    }

    #[test]
    fn fully_qualified_and_primitive_array_types() {
        let input = "==> Preparing: UPDATE t SET ts=?, arr=?, nm=? WHERE id=?\n==> Parameters: 2026-01-02 03:04:05(java.sql.Timestamp), [I@abc123(int[]), hello(String), 5(Long)";
        let r = parse_log(input).unwrap();
        assert_eq!(r.sql, "UPDATE t SET ts='2026-01-02 03:04:05', arr='[I@abc123', nm='hello' WHERE id=5");
        assert!(r.warnings.is_empty());
    }

    #[test]
    fn multiline_param_value_keeps_newline_and_stops_after_close() {
        // 第 1 个参数值里含换行和逗号、单引号；后面还有一行带括号的普通日志，绝不能被吞进来。
        let input = "==> Preparing: SELECT * FROM user WHERE note = ? AND age = ?\n\
                     ==> Parameters: 第一行\n\
                     第二行, 'OK'(String), 18(Integer)\n\
                     2026-01-01 12:00:00 INFO finished (cost 5ms)";
        let r = parse_log(input).unwrap();
        assert_eq!(r.param_count, 2);
        assert_eq!(
            r.sql,
            "SELECT * FROM user WHERE note = '第一行\n第二行, ''OK''' AND age = 18"
        );
        assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    }

    #[test]
    fn second_param_multiline_and_trailing_newline_preserved() {
        // 第 2 个参数值末尾自带一个换行，随后才是 (String) 类型后缀。
        let input = "==> Preparing: UPDATE t SET a=?, b=?\n==> Parameters: 1(Integer), line1\nline2\n(String)";
        let r = parse_log(input).unwrap();
        assert_eq!(r.sql, "UPDATE t SET a=1, b='line1\nline2\n'");
        assert_eq!(r.param_count, 2);
    }

    #[test]
    fn multiline_params_stopped_by_mybatis_marker_line() {
        // 参数日志本身不完整时遇到 <== Total 标记行，停止拼接参数，不把标记行并进参数值。
        let input = "==> Preparing: SELECT ? FROM t\n==> Parameters: broken\n<== Total: 1";
        let r = parse_log(input).unwrap();
        assert_eq!(r.sql, "SELECT ? FROM t", "参数未闭合到 (类型) 时不瞎猜，保留 ?");
        assert!(!r.sql.contains("Total"), "标记行不并入参数值");
        assert_eq!(r.warnings.len(), 1);
    }


    #[test]
    fn parameters_on_next_line_after_colon_are_parsed() {
        // 情况 1：Parameters: 后为空，OK 和 18 在下一行
        let log1 = "==> Preparing: SELECT * FROM user WHERE name = ? AND age = ?\n==> Parameters: \nOK(String), 18(Integer)";
        let r = parse_log(log1).unwrap();
        assert_eq!(r.sql, "SELECT * FROM user WHERE name = 'OK' AND age = 18", "{r:?}");
        assert!(r.warnings.is_empty(), "{:?}", r.warnings);

        // 情况 2：Parameters: 后紧跟换行（无尾随空格），参数在下一行，后面还跟着业务日志
        let log2 = "==> Preparing: SELECT id FROM user WHERE name=? AND age=?\n==> Parameters:\nOK(String), 18(Integer)\n2026-01-01 12:00:00 INFO select finished";
        let r2 = parse_log(log2).unwrap();
        assert_eq!(r2.sql, "SELECT id FROM user WHERE name='OK' AND age=18", "{r2:?}");
        assert!(r2.warnings.is_empty());

        // 情况 3：第一个参数在 Parameters 行尾、第二个参数折到下一行（逗号结尾）
        let log3 = "==> Preparing: SELECT id FROM user WHERE name=? AND age=?\n==> Parameters: OK(String),\n18(Integer)";
        let r3 = parse_log(log3).unwrap();
        assert_eq!(r3.sql, "SELECT id FROM user WHERE name='OK' AND age=18", "{r3:?}");
    }

    #[test]
    fn multiline_value_preserves_blank_lines_inside_value() {
        let log = "==> Preparing: UPDATE t SET remark=? WHERE id=?\n==> Parameters: 第一行\n\n第三行OK(String), 18(Integer)";
        let r = parse_log(log).unwrap();
        assert_eq!(r.sql, "UPDATE t SET remark='第一行\n\n第三行OK' WHERE id=18", "{r:?}");
    }

    #[test]
    fn bad_input_returns_clear_error() {
        assert!(parse_log("").is_err());
        assert!(parse_log("普通日志没有 SQL").is_err());
    }
}
