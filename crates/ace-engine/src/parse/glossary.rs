//! Chinese -> English code vocabulary, used to give Chinese queries a lexical foothold
//! in an English codebase.
//!
//! The FTS5 channel already tokenises Chinese into bigrams, which works when the
//! *documents* contain Chinese. It does nothing when the corpus is English and only the
//! question is Chinese -- which is the normal case for a Chinese developer searching a
//! Rust/Go/Java repository. Measured on the bilingual recall set, Chinese queries scored
//! Hit@5 = 0.000 for exactly this reason: the bigrams matched nothing at all.
//!
//! So the query is translated at the *term* level, not the sentence level. No model, no
//! network: a table of the words that actually appear in identifiers, function names and
//! comments. Multi-character phrases are matched longest-first so `置信度` beats `度` and
//! `全文检索` beats `检索`.
//!
//! Deliberately general-purpose vocabulary. It was written from how Chinese developers
//! talk about code, not from the evaluation set, and it is scored on that set only once.

/// (Chinese term, English tokens that appear in code).
///
/// Kept as a flat slice rather than a map so the whole table is reviewable in one screen
/// and diffable when someone adds a term.
const GLOSSARY: &[(&str, &[&str])] = &[
    // --- graph / symbols -------------------------------------------------
    ("符号", &["symbol"]),
    ("调用边", &["edge", "call"]),
    ("调用关系", &["edge", "call", "reference"]),
    ("调用", &["call", "invoke", "invocation"]),
    ("被谁调用", &["caller", "reference", "reference"]),
    ("引用", &["reference", "ref"]),
    ("定义", &["definition", "def"]),
    ("声明", &["declaration", "declare"]),
    ("实现", &["impl", "implement"]),
    ("接口", &["trait", "interface"]),
    ("结构体", &["struct"]),
    ("枚举", &["enum"]),
    ("节点", &["node"]),
    ("图", &["graph"]),
    ("边", &["edge"]),
    ("权重", &["weight"]),
    ("置信度", &["confidence"]),
    ("置信", &["confidence"]),
    ("消歧", &["disambiguate", "resolve"]),
    ("级联", &["cascade"]),
    ("逐级", &["cascade", "level"]),
    ("层级", &["hierarchy", "depth", "level"]),
    ("导入", &["import"]),
    ("依赖", &["dependency", "dep"]),
    ("重导出", &["reexport", "reexport"]),
    ("跨文件", &["cross", "file"]),
    ("跨模块", &["cross", "module"]),
    ("编译器", &["compiler", "scip"]),
    ("语法树", &["ast", "tree", "sitter"]),
    ("抽象语法树", &["ast", "tree"]),
    ("抽取", &["extract"]),
    ("提取", &["extract"]),
    ("解析", &["resolve", "parse"]),
    ("解析器", &["resolver", "parser"]),
    ("遍历", &["walk", "traverse", "visit"]),
    ("递归", &["recurse", "recursive"]),
    ("环", &["cycle", "loop"]),
    ("死循环", &["infinite", "loop", "cycle"]),
    // --- retrieval -------------------------------------------------------
    ("检索", &["search", "retrieval", "query"]),
    ("全文检索", &["fts", "fulltext", "search"]),
    ("搜索", &["search", "grep"]),
    ("全局搜索", &["grep", "search", "workspace"]),
    ("查询", &["query"]),
    ("召回", &["recall", "retrieval"]),
    ("词法", &["lexical", "lex", "bm25"]),
    ("语义", &["semantic", "embedding", "vector"]),
    ("融合", &["fuse", "fusion", "rrf", "merge"]),
    ("候选", &["candidate", "hit"]),
    ("排序", &["sort", "rank", "order"]),
    ("重排", &["rerank", "rank"]),
    ("打分", &["score", "rank"]),
    ("分数", &["score"]),
    ("相似度", &["similarity", "cosine"]),
    ("余弦", &["cosine"]),
    ("最近邻", &["nearest", "neighbor", "knn"]),
    ("近似", &["ann", "approximate"]),
    ("向量", &["vector", "embedding"]),
    ("嵌入", &["embed", "embedding"]),
    ("半精度", &["f16", "half"]),
    ("单精度", &["f32", "float"]),
    ("网页排名", &["pagerank"]),
    ("个性化", &["personalized", "personalised"]),
    ("相关文件", &["related", "file"]),
    ("目录", &["dir", "directory"]),
    ("前缀", &["prefix"]),
    ("路径", &["path"]),
    ("相对路径", &["relative", "path"]),
    ("后缀", &["extension", "ext", "suffix"]),
    ("文件名", &["filename", "file"]),
    ("工作区", &["workspace", "root"]),
    ("根目录", &["root"]),
    ("仓库", &["repo", "repository"]),
    ("代码块", &["chunk", "block"]),
    ("分块", &["chunk"]),
    ("切分", &["split", "chunk", "slice"]),
    ("滑动窗口", &["window", "sliding"]),
    ("窗口", &["window"]),
    ("重叠", &["overlap"]),
    ("加权平均", &["weighted", "average", "mean"]),
    ("池化", &["pool", "pooling"]),
    ("长文本", &["text", "long"]),
    ("词元", &["token"]),
    ("令牌", &["token"]),
    ("预算", &["budget"]),
    ("紧凑", &["compact", "peek"]),
    ("预览", &["peek", "preview"]),
    ("大纲", &["outline"]),
    ("渲染", &["render", "format"]),
    ("展开", &["expand", "depth"]),
    ("深度", &["depth"]),
    ("截断", &["truncate", "cut"]),
    ("压缩", &["compress", "compress"]),
    ("估算", &["estimate"]),
    ("分词", &["tokenize", "tokenizer"]),
    ("二元组", &["bigram"]),
    ("标识符", &["identifier", "ident"]),
    ("驼峰", &["camel"]),
    ("下划线", &["snake", "underscore"]),
    ("大小写", &["case", "lower", "upper"]),
    // --- storage ---------------------------------------------------------
    ("数据库", &["db", "database", "sqlite"]),
    ("表", &["table"]),
    ("索引", &["index"]),
    ("建索引", &["index", "build"]),
    ("事务", &["transaction", "tx"]),
    ("触发器", &["trigger"]),
    ("外键", &["foreign", "key"]),
    ("主键", &["primary", "key"]),
    ("列", &["column", "col"]),
    ("行号", &["line"]),
    ("字节", &["byte"]),
    ("字符", &["char"]),
    ("编码", &["encoding", "utf8"]),
    ("缓存", &["cache"]),
    ("磁盘", &["disk", "file"]),
    ("持久化", &["persist", "save"]),
    ("快照", &["snapshot"]),
    ("写者", &["writer"]),
    ("单写", &["single", "writer"]),
    ("迁移", &["migration", "migrate"]),
    ("对账", &["reconcile"]),
    ("一致", &["consistent", "consistency"]),
    ("漂移", &["drift"]),
    ("增量", &["incremental", "delta"]),
    ("全量", &["full", "rebuild"]),
    ("重建", &["rebuild", "reindex"]),
    ("过期", &["stale"]),
    ("陈旧", &["stale"]),
    ("保鲜", &["fresh", "freshness", "stale"]),
    ("同步", &["sync", "synchronize"]),
    ("监控", &["watch", "monitor"]),
    ("监听", &["watch", "listen"]),
    ("去抖", &["debounce"]),
    ("改动", &["change", "modify"]),
    ("修改", &["modify", "change", "edit"]),
    ("删除", &["delete", "remove"]),
    ("新增", &["add", "new", "insert"]),
    ("插入", &["insert"]),
    ("更新", &["update"]),
    // --- git -------------------------------------------------------------
    ("提交", &["commit"]),
    ("历史", &["history"]),
    ("分支", &["branch"]),
    ("合并", &["merge"]),
    ("变更集", &["diff", "change"]),
    ("架构", &["architecture", "arch"]),
    ("决策", &["decision", "adr"]),
    ("记录", &["record", "log"]),
    ("扫描", &["scan", "walk"]),
    ("导出", &["export"]),
    ("离线", &["offline"]),
    ("共同改动", &["cochange", "co-change"]),
    // --- privacy / safety ------------------------------------------------
    ("脱敏", &["redact", "sanitize", "mask"]),
    ("密钥", &["secret", "key", "token"]),
    ("隐私", &["privacy", "pii"]),
    ("敏感", &["sensitive", "secret"]),
    ("安全", &["safe", "secure"]),
    ("校验", &["verify", "checksum", "validate"]),
    ("验证", &["verify", "test", "validate"]),
    ("拒绝", &["reject", "refuse", "error"]),
    ("标记", &["marker", "flag"]),
    ("拦截", &["block", "deny"]),
    ("宽泛", &["broad", "wide"]),
    ("钩子", &["hook"]),
    ("安装", &["install", "setup"]),
    ("卸载", &["uninstall", "remove"]),
    ("配置", &["config", "configuration"]),
    ("破坏", &["preserve", "break"]),
    ("保留", &["preserve", "keep"]),
    // --- networking / runtime -------------------------------------------
    ("请求", &["request"]),
    ("响应", &["response"]),
    ("客户端", &["client"]),
    ("服务", &["server", "service"]),
    ("端口", &["port"]),
    ("协议", &["protocol"]),
    ("消息", &["message"]),
    ("事件", &["event"]),
    ("通知", &["notify", "notification"]),
    ("回调", &["callback"]),
    ("超时", &["timeout"]),
    ("重试", &["retry"]),
    ("退避", &["backoff"]),
    ("限流", &["rate", "limit"]),
    ("并发", &["concurrent", "parallel"]),
    ("线程", &["thread"]),
    ("异步", &["async", "await"]),
    ("锁", &["lock", "mutex"]),
    ("错误", &["error", "err"]),
    ("异常", &["error", "panic", "exception"]),
    ("日志", &["log", "tracing"]),
    ("环境变量", &["env", "environment"]),
    // --- tooling ---------------------------------------------------------
    ("命令行", &["cli", "command"]),
    ("参数", &["arg", "param", "argument"]),
    ("返回值", &["return"]),
    ("函数", &["function", "fn"]),
    ("方法", &["method", "fn"]),
    ("模块", &["module", "mod"]),
    ("包", &["crate", "package"]),
    ("版本", &["version"]),
    ("发布", &["release", "publish"]),
    ("打包", &["package", "dist", "bundle"]),
    ("测试", &["test", "spec"]),
    ("基准", &["bench", "benchmark"]),
    ("性能", &["perf", "performance", "latency"]),
    ("延迟", &["latency", "duration"]),
    ("内存", &["memory", "alloc"]),
    ("工具", &["tool"]),
    ("执行", &["execute", "run", "exec"]),
    ("生成", &["generate", "generated"]),
    ("自动生成", &["generated", "autogen"]),
    ("识别", &["detect", "identify"]),
    ("判断", &["detect", "is", "check"]),
    ("跳过", &["skip", "ignore"]),
    ("忽略", &["ignore", "exclude"]),
    ("匹配", &["match"]),
    ("正则", &["regex", "pattern"]),
    ("模式", &["pattern", "mode"]),
    ("归类", &["classify", "category"]),
    ("分类", &["classify", "category"]),
    ("统计", &["stats", "statistics", "count"]),
    ("状态", &["status", "state"]),
    ("列表", &["list"]),
    ("映射", &["map", "mapping"]),
    ("集合", &["set", "collection"]),
    ("队列", &["queue"]),
    ("栈", &["stack"]),
    ("哈希", &["hash"]),
    ("加密", &["encrypt", "crypto"]),
    ("签名", &["sign", "signature"]),
    ("注释", &["comment"]),
    ("文档", &["doc", "document", "readme"]),
    ("说明", &["doc", "comment", "readme"]),
];

/// Longest phrase in the table, in `char`s. Bounds the per-position match attempt.
/// Derived from the table, not hand-maintained: a hand-written 4 once stopped matching
/// a 5-character entry someone added below, silently -- the phrase just never expanded.
const MAX_TERM_CHARS: usize = longest_term_chars();

/// `str::chars().count()` as a `const fn` (counting non-continuation UTF-8 bytes).
const fn char_count(s: &str) -> usize {
    let b = s.as_bytes();
    let mut i = 0;
    let mut n = 0;
    while i < b.len() {
        if b[i] & 0xC0 != 0x80 {
            n += 1;
        }
        i += 1;
    }
    n
}

const fn longest_term_chars() -> usize {
    let mut max = 0;
    let mut i = 0;
    while i < GLOSSARY.len() {
        let n = char_count(GLOSSARY[i].0);
        if n > max {
            max = n;
        }
        i += 1;
    }
    max
}

/// Translates the Chinese terms found in `query` into English code vocabulary.
///
/// Returns at most [`MAX_EXPANSIONS`] terms, longest phrase wins at each position, so a
/// query containing `全文检索` expands to `fts`/`fulltext`/`search` rather than to whatever
/// `检索` alone would have produced.
pub fn expand_cjk_terms(query: &str) -> Vec<String> {
    let chars: Vec<char> = query.chars().collect();
    let mut out: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        let mut matched = 0usize;
        let mut hit: Option<&[&str]> = None;
        // Longest-first: try 4, 3, 2 characters at this position.
        for len in (2..=MAX_TERM_CHARS).rev() {
            if i + len > chars.len() {
                continue;
            }
            let candidate: String = chars[i..i + len].iter().collect();
            if let Some((_, english)) = GLOSSARY.iter().find(|(zh, _)| *zh == candidate) {
                matched = len;
                hit = Some(english);
                break;
            }
        }
        match hit {
            Some(english) => {
                for term in english {
                    let term = term.to_string();
                    if !out.contains(&term) {
                        out.push(term);
                    }
                }
                i += matched;
            }
            None => i += 1,
        }
    }
    out.truncate(MAX_EXPANSIONS);
    out
}

/// How many translated terms one query may contribute.
///
/// A long Chinese sentence hits a dozen glossary entries; each one adds an `OR` branch to
/// the FTS query, and past a point the branches stop discriminating and start matching
/// everything.
const MAX_EXPANSIONS: usize = 14;

/// Builds an FTS5 `OR` query over the translated terms, or `None` when nothing translated.
pub fn build_expansion_query(query: &str) -> Option<String> {
    let terms = expand_cjk_terms(query);
    if terms.is_empty() {
        return None;
    }
    Some(
        terms
            .into_iter()
            .map(|t| format!("\"{}\"", t.replace('"', "")))
            .collect::<Vec<_>>()
            .join(" OR "),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_translates_the_words_that_appear_in_identifiers() {
        let terms = expand_cjk_terms("调用边按置信度逐级解析");
        assert!(terms.contains(&"edge".to_string()), "got {terms:?}");
        assert!(terms.contains(&"call".to_string()));
        assert!(terms.contains(&"confidence".to_string()));
        assert!(terms.contains(&"cascade".to_string()));
    }

    #[test]
    fn test_longest_phrase_wins() {
        // `全文检索` must not degrade into whatever `检索` alone means.
        let terms = expand_cjk_terms("全文检索");
        assert!(terms.contains(&"fts".to_string()), "got {terms:?}");
    }

    #[test]
    fn test_english_only_query_produces_no_expansion() {
        assert!(expand_cjk_terms("resolve_edges_in_tx").is_empty());
        assert!(build_expansion_query("hybrid search").is_none());
    }

    #[test]
    fn test_punctuation_and_particles_are_skipped_without_stalling() {
        // Mixed script, punctuation, and particles must not loop or eat the real terms.
        let terms = expand_cjk_terms("这个函数是怎么把索引建起来的？");
        assert!(terms.contains(&"function".to_string()), "got {terms:?}");
        assert!(terms.contains(&"index".to_string()));
    }

    #[test]
    fn test_expansion_count_is_capped() {
        // A whole paragraph of glossary words must not turn into a 40-branch OR.
        let long = "符号 调用 导入 解析 索引 向量 嵌入 检索 融合 排序 缓存 事务 提交 历史 测试 基准 性能 延迟 内存 工具";
        let terms = expand_cjk_terms(long);
        assert!(terms.len() <= MAX_EXPANSIONS, "got {} terms", terms.len());
    }

    #[test]
    fn test_query_is_quoted_and_or_joined() {
        let q = build_expansion_query("调用边").unwrap();
        assert!(q.contains("\"edge\""), "got {q}");
        assert!(q.contains(" OR "));
    }

    /// `MAX_TERM_CHARS` is derived from the table; this pins the rule that the longest
    /// entry actually expands. When the constant was a hand-written 4, a longer phrase
    /// added to the table would silently never match.
    #[test]
    fn test_the_longest_glossary_phrase_still_expands() {
        let (longest, _) = GLOSSARY
            .iter()
            .max_by_key(|(zh, _)| char_count(zh))
            .expect("glossary is non-empty");
        assert!(char_count(longest) > 2, "table has no multi-char phrase");
        assert!(
            char_count(longest) == MAX_TERM_CHARS,
            "MAX_TERM_CHARS must track the table: longest is {longest} ({})",
            char_count(longest)
        );
        assert!(
            !expand_cjk_terms(longest).is_empty(),
            "the longest phrase {longest} must translate, not silently miss"
        );
    }
}
