mod image;
mod link;

use crate::github::{Contributor, GitTreeEntry, Release, Repository, client};
use crate::jenkins::{JenkinsBuildInfo, artifact_url};
use crate::plugin::{
    Author, Dependency, GalleryItem, License, Links, Plugin, Version, VersionFile,
};
use regex::Regex;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::LazyLock;
use tracing::debug;

fn parse_timestamp(iso_string: &str) -> u64 {
    use chrono::{DateTime, Utc};
    DateTime::parse_from_rfc3339(iso_string)
        .ok()
        .map(|dt| dt.with_timezone(&Utc).timestamp() as u64)
        .unwrap_or(0)
}

fn project_updated_timestamp(repo: &Repository, releases: &[Release]) -> u64 {
    let pushed_at = parse_timestamp(&repo.pushed_at);
    let latest_release_at = releases
        .iter()
        .map(|release| parse_timestamp(&release.published_at))
        .max()
        .unwrap_or(0);

    let activity_at = pushed_at.max(latest_release_at);
    if activity_at > 0 {
        activity_at
    } else {
        parse_timestamp(&repo.updated_at)
    }
}

const CATEGORIES: &[&str] = &[
    "adventure",
    "cursed",
    "decoration",
    "economy",
    "equipment",
    "food",
    "game-mechanics",
    "library",
    "magic",
    "management",
    "minigame",
    "mobs",
    "optimization",
    "social",
    "storage",
    "technology",
    "transportation",
    "utility",
    "world-generation",
];

pub const TARGET_IDS: &[&str] = &["nkx", "nkmot", "pnx", "lumi"];

const MANIFEST_FILENAMES: &[&str] = &["plugin.yml", "powernukkitx.yml", "nukkit.yml"];

#[derive(Default)]
pub(crate) struct BuildOptions<'a> {
    pub prefetched_tree: Option<Vec<GitTreeEntry>>,
    pub updating: Option<&'a Plugin>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum DetectionConfidence {
    Low,
    Medium,
    High,
}

impl DetectionConfidence {
    fn as_str(self) -> &'static str {
        match self {
            DetectionConfidence::Low => "low",
            DetectionConfidence::Medium => "medium",
            DetectionConfidence::High => "high",
        }
    }

    fn promote(&mut self, other: DetectionConfidence) {
        if other > *self {
            *self = other;
        }
    }
}

#[derive(Debug, Clone)]
struct TargetDetection {
    targets: Vec<String>,
    confidence: DetectionConfidence,
}

pub struct PostProcessContext<'a> {
    pub owner: &'a str,
    pub repo: &'a str,
    pub branch: &'a str,
}

type ImageProcessorFn =
    fn(&str, &PostProcessContext, &mut Vec<GalleryItem>, &HashSet<&str>) -> String;
type LinkProcessorFn = fn(&str, &PostProcessContext) -> String;

static IMAGE_PROCESSORS: &[ImageProcessorFn] =
    &[image::process_html_images, image::process_md_images];
static LINK_PROCESSORS: &[LinkProcessorFn] = &[link::process_md_links, link::process_html_links];

fn process_readme(
    readme: &str,
    ctx: &PostProcessContext,
    tree: &[GitTreeEntry],
) -> (String, Vec<GalleryItem>) {
    let mut content = readme.to_string();
    let mut gallery = Vec::new();
    let blobs: HashSet<&str> = tree
        .iter()
        .filter(|entry| entry.entry_type == "blob")
        .map(|entry| entry.path.as_str())
        .collect();

    for processor in IMAGE_PROCESSORS {
        content = processor(&content, ctx, &mut gallery, &blobs);
    }

    for processor in LINK_PROCESSORS {
        content = processor(&content, ctx);
    }

    (content, gallery)
}

/// 截断的 git tree 会漏掉模块清单与 README 资源,不能当作完整数据使用。
pub(crate) const TREE_TRUNCATED: &str = "tree truncated by GitHub";

fn get_tree(owner: &str, repo: &str, branch: &str) -> Result<Vec<GitTreeEntry>, String> {
    let tree = client()
        .get_tree(owner, repo, branch)
        .map_err(|e| format!("Failed to get tree: {}", e))?;
    if tree.truncated {
        return Err(TREE_TRUNCATED.to_string());
    }
    Ok(tree.tree)
}

fn find_logo_url(tree: &[GitTreeEntry], owner: &str, repo: &str, branch: &str) -> Option<String> {
    let logo_paths = [
        ".github/img/logo.png",
        ".github/img/icon.png",
        "logo.png",
        "icon.png",
    ];

    for path in &logo_paths {
        if tree.iter().any(|e| e.path == *path) {
            return Some(format!(
                "https://raw.githubusercontent.com/{}/{}/{}/{}",
                owner, repo, branch, path
            ));
        }
    }
    None
}

fn to_raw_url(owner: &str, repo: &str, branch: &str, path: &str) -> String {
    format!(
        "https://raw.githubusercontent.com/{}/{}/{}/{}",
        owner, repo, branch, path
    )
}

fn find_gallery_items(
    tree: &[GitTreeEntry],
    owner: &str,
    repo: &str,
    branch: &str,
) -> Vec<GalleryItem> {
    let gallery_dir = ".github/img/";
    let excluded = ["logo.png", "icon.png"];

    tree.iter()
        .filter(|e| {
            e.entry_type == "blob"
                && e.path.starts_with(gallery_dir)
                && e.path.ends_with(".png")
                && !excluded.iter().any(|ex| e.path.ends_with(ex))
        })
        .map(|e| GalleryItem {
            url: format!(
                "https://raw.githubusercontent.com/{}/{}/{}/{}",
                owner, repo, branch, e.path
            ),
            title: String::new(),
            description: String::new(),
            created: String::new(),
        })
        .collect()
}

fn manifest_filename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// 服务端插件加载器真正认识的描述符:NukkitX/Nukkit-MOT 读 nukkit.yml 再读
/// plugin.yml,PNX 读 powernukkitx.yml → nukkit.yml → plugin.yml。
fn is_nukkit_descriptor(path: &str) -> bool {
    manifest_filename(path) == "nukkit.yml"
}

pub(crate) fn is_plugin_manifest_path(path: &str) -> bool {
    path.contains("src/main/resources") && MANIFEST_FILENAMES.contains(&manifest_filename(path))
}

/// PNX `@PluginMeta` 注解型清单:源码中没有 yml,由 PNX-APT 在编译期
/// 生成 powernukkitx.yml。此类清单只能来自代码搜索命中或历史索引,
/// 不会由文件树扫描产生(树里无法确认注解内容)。
pub(crate) fn is_annotation_manifest_path(path: &str) -> bool {
    path.ends_with(".java")
}

pub(crate) fn find_plugin_manifest_paths(tree: &[GitTreeEntry]) -> Vec<String> {
    let mut paths: Vec<String> = tree
        .iter()
        .filter(|entry| entry.entry_type == "blob" && is_plugin_manifest_path(&entry.path))
        .map(|entry| entry.path.clone())
        .collect();

    paths.sort();
    paths.dedup();
    paths
}

fn ordered_targets(targets: &BTreeSet<&'static str>) -> Vec<String> {
    TARGET_IDS
        .iter()
        .filter(|target| targets.contains(**target))
        .map(|target| (*target).to_string())
        .collect()
}

fn module_key_from_manifest_path(path: &str) -> String {
    for marker in ["src/main/resources", "src/main/java"] {
        if let Some(pos) = path.find(marker) {
            return path[..pos].trim_end_matches('/').to_string();
        }
    }
    String::new()
}

fn group_manifest_paths(manifest_paths: &[String]) -> Vec<Vec<String>> {
    let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for path in manifest_paths
        .iter()
        .filter(|path| is_plugin_manifest_path(path) || is_annotation_manifest_path(path))
    {
        groups
            .entry(module_key_from_manifest_path(path))
            .or_default()
            .push(path.clone());
    }

    for paths in groups.values_mut() {
        paths.sort();
        paths.dedup();
    }

    groups.into_values().collect()
}

fn find_build_file_paths<'a>(tree: &'a [GitTreeEntry], plugin_yml_path: &str) -> Vec<&'a str> {
    let module_key = module_key_from_manifest_path(plugin_yml_path);

    let build_names = ["build.gradle.kts", "build.gradle", "pom.xml"];

    let mut expected: Vec<String> = Vec::new();

    // Module-level build files (for multi-module projects)
    if !module_key.is_empty() {
        for name in &build_names {
            expected.push(format!("{}/{}", module_key, name));
        }
        // 嵌套子模块的中间父级构建脚本(如 platforms/nukkit 对应的 platforms/build.gradle),
        // 供父级统一声明依赖时回退检测使用
        let segments: Vec<&str> = module_key.split('/').collect();
        let mut parent_prefix = String::new();
        for segment in &segments[..segments.len().saturating_sub(1)] {
            if !parent_prefix.is_empty() {
                parent_prefix.push('/');
            }
            parent_prefix.push_str(segment);
            for name in &build_names {
                expected.push(format!("{}/{}", parent_prefix, name));
            }
        }
    }

    // Root-level build files
    for name in &build_names {
        expected.push(name.to_string());
    }

    // Gradle version catalog
    expected.push("gradle/libs.versions.toml".to_string());

    tree.iter()
        .filter(|e| {
            e.entry_type == "blob" && expected.iter().any(|exp| e.path.eq_ignore_ascii_case(exp))
        })
        .map(|e| e.path.as_str())
        .collect()
}

fn contains_any(content_lower: &str, indicators: &[&str]) -> bool {
    indicators
        .iter()
        .any(|indicator| content_lower.contains(indicator))
}

fn detect_targets_from_topics(topics: &[String]) -> (BTreeSet<&'static str>, DetectionConfidence) {
    let mut targets = BTreeSet::new();
    let mut confidence = DetectionConfidence::Low;

    for topic in topics {
        match topic.as_str() {
            "nukkit-plugin" => {
                targets.insert("nkx");
                targets.insert("nkmot");
                confidence.promote(DetectionConfidence::Medium);
            }
            "nukkit-mot-plugin" => {
                targets.insert("nkmot");
                confidence.promote(DetectionConfidence::Medium);
            }
            "powernukkitx-plugin" | "pnx-plugin" => {
                targets.insert("pnx");
                confidence.promote(DetectionConfidence::High);
            }
            "powernukkitx" | "pnx" => {
                targets.insert("pnx");
                confidence.promote(DetectionConfidence::Medium);
            }
            "lumi-plugin" => {
                targets.insert("lumi");
                confidence.promote(DetectionConfidence::High);
            }
            _ => {}
        }
    }

    (targets, confidence)
}

fn detect_targets_from_build_content(
    content_lower: &str,
) -> (BTreeSet<&'static str>, DetectionConfidence) {
    const NKX_INDICATORS: &[&str] = &["cloudburstmc", "repo.nukkitx.com"];
    const NKMOT_INDICATORS: &[&str] = &["memoriesoftime", "nukkit-mot"];
    // 2026-07 起 PNX 包名由 cn.powernukkitx 迁移到 org.powernukkitx,
    // 新官方 maven 仓库为 repo.powernukkitx.org。cn.powernukkitx 域名已被
    // Allay 重定向,不再作为官方信号列出;旧构建仍会命中泛 powernukkitx 子串
    const PNX_INDICATORS: &[&str] = &[
        "org.powernukkitx",
        "powernukkitx",
        "powernukkit/powernukkitx",
        "repo.powernukkitx.org",
    ];
    const LUMI_INDICATORS: &[&str] = &[
        "repo.lumi.su",
        "com.koshakmine:lumi",
        "<groupid>com.koshakmine</groupid>",
        "<artifactid>lumi</artifactid>",
    ];
    const LUMI_AUXILIARY_INDICATORS: &[&str] = &["repo.luminiadev.com"];

    let mut targets = BTreeSet::new();
    let has_lumi_auxiliary_hint = contains_any(content_lower, LUMI_AUXILIARY_INDICATORS);

    if contains_any(content_lower, PNX_INDICATORS) {
        targets.insert("pnx");
    }
    if contains_any(content_lower, LUMI_INDICATORS) {
        targets.insert("lumi");
    }
    if contains_any(content_lower, NKX_INDICATORS) {
        targets.insert("nkx");
    }
    if contains_any(content_lower, NKMOT_INDICATORS) {
        targets.insert("nkmot");
    }

    if !targets.is_empty() {
        return (targets, DetectionConfidence::High);
    }

    if content_lower.contains("cn.nukkit") {
        // `repo.luminiadev.com` (legacy Lumi domain) is a weak ecosystem hint. It only
        // expands the generic `cn.nukkit` fallback instead of deciding the runtime on its own.
        if has_lumi_auxiliary_hint {
            targets.insert("lumi");
        }
        targets.insert("nkx");
        targets.insert("nkmot");
        return (targets, DetectionConfidence::Medium);
    }

    (targets, DetectionConfidence::Low)
}

fn select_primary_manifest_path(manifest_paths: &[String]) -> Option<&str> {
    ordered_manifest_candidates(manifest_paths)
        .first()
        .map(|path| path.as_str())
}

/// 由清单本身推断目标运行时:
/// - powernukkitx.yml / @PluginMeta 注解是 PNX 专属信号
/// - nukkit.yml 是 Nukkit 系(NukkitX / Nukkit-MOT / PNX)加载器都支持的描述符
fn manifest_implied_targets(
    manifest_paths: &[String],
) -> (BTreeSet<&'static str>, DetectionConfidence) {
    let mut targets = BTreeSet::new();
    let mut confidence = DetectionConfidence::Low;

    if manifest_paths
        .iter()
        .any(|path| manifest_filename(path) == "powernukkitx.yml")
    {
        targets.insert("pnx");
        confidence.promote(DetectionConfidence::High);
    }
    if manifest_paths
        .iter()
        .any(|path| is_annotation_manifest_path(path))
    {
        targets.insert("pnx");
        confidence.promote(DetectionConfidence::High);
    }
    if manifest_paths.iter().any(|path| is_nukkit_descriptor(path)) {
        targets.insert("nkx");
        targets.insert("nkmot");
        targets.insert("pnx");
        confidence.promote(DetectionConfidence::Medium);
    }

    (targets, confidence)
}

const VERSION_CATALOG_PATH: &str = "gradle/libs.versions.toml";

fn is_version_catalog_path(path: &str) -> bool {
    path.eq_ignore_ascii_case(VERSION_CATALOG_PATH)
}

fn merge_build_targets(
    content_lower: &str,
    targets: &mut BTreeSet<&'static str>,
    confidence: &mut DetectionConfidence,
) {
    let (build_targets, build_confidence) = detect_targets_from_build_content(content_lower);
    if !build_targets.is_empty() {
        targets.extend(build_targets);
        confidence.promote(build_confidence);
    }
}

fn clean_build(content: &str) -> String {
    // POM 正文中的撇号、引号和 URL 不遵循 Gradle 字符串的转义规则。
    let content = content.trim_start_matches('\u{feff}').trim_start();
    if content.starts_with('<') {
        static XML_COMMENT: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?s)<!--.*?(?:-->|\z)").expect("valid XML comment pattern")
        });
        return XML_COMMENT.replace_all(content, "").into_owned();
    }
    // 先把整个字符串作为一个词处理，避免 URL、META-INF/* 和字符串中的大括号改变作用域。
    static GRADLE_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?xs)
            // [^\n]* | /\* .*? (?:\*/|\z)
            | """ .*? (?:"""|\z) | ''' .*? (?:'''|\z)
            | " (?: \\. | [^"\\] )* " | ' (?: \\. | [^'\\] )* '
            | [\{\}]
        "#,
        )
        .expect("valid Gradle token pattern")
    });
    let mut active = String::with_capacity(content.len());
    let mut end = 0;
    let mut constraint_depth = 0;
    for token in GRADLE_TOKEN.find_iter(content) {
        let gap = &content[end..token.start()];
        end = token.end();
        let value = token.as_str();
        if constraint_depth > 0 {
            match value {
                "{" => constraint_depth += 1,
                "}" => constraint_depth -= 1,
                _ => {}
            }
            if constraint_depth == 0 {
                active.push('}');
            }
            continue;
        }
        active.push_str(gap);
        match value {
            // constraints 中的版本约束不会把库加入 classpath。
            "{" if active.trim_end().ends_with("constraints") => {
                constraint_depth = 1;
                active.push('{');
            }
            "{" | "}" => active.push_str(value),
            _ if value.starts_with('/') => active.push(' '),
            // 示例脚本中的换行和分隔符不能开始新的依赖声明。
            _ if value.contains(['\n', '\r']) => active.push_str("\"\""),
            _ => active.push_str(&value.replace([';', '{', '}'], " ")),
        }
    }
    if constraint_depth == 0 {
        active.push_str(&content[end..]);
    }
    active
}

fn catalog_library_coordinate(spec: &toml::Value) -> Option<String> {
    if let Some(text) = spec.as_str() {
        return Some(text.to_string());
    }
    let table = spec.as_table()?;
    if let Some(module) = table.get("module").and_then(|v| v.as_str()) {
        return Some(module.to_string());
    }
    match (
        table.get("group").and_then(|v| v.as_str()),
        table.get("name").and_then(|v| v.as_str()),
    ) {
        (Some(group), Some(name)) => Some(format!("{group}:{name}")),
        _ => None,
    }
}

fn catalog_library_coordinates(catalog_toml: &str) -> Vec<(String, String)> {
    let Ok(root) = toml::from_str::<toml::Table>(catalog_toml) else {
        return Vec::new();
    };
    let empty_libraries = toml::Table::new();
    let libraries = root
        .get("libraries")
        .and_then(|value| value.as_table())
        .unwrap_or(&empty_libraries);

    let mut coordinates: Vec<(String, String)> = libraries
        .iter()
        .filter_map(|(alias, spec)| {
            catalog_library_coordinate(spec)
                .map(|coord| (alias.to_lowercase(), coord.to_lowercase()))
        })
        .collect();

    // [bundles] 展开为 `bundles.<bundle>` 别名的多条坐标:libs.bundles.* 引用命中时
    // 即可一次解析出组内所有库坐标,且不会与同名普通库别名混淆
    if let Some(bundles) = root.get("bundles").and_then(|value| value.as_table()) {
        for (bundle_name, members) in bundles {
            let Some(member_names) = members.as_array() else {
                continue;
            };
            for member in member_names.iter().filter_map(|value| value.as_str()) {
                let spec = libraries.get(member).or_else(|| {
                    let lower = member.to_lowercase();
                    libraries
                        .iter()
                        .find(|(alias, _)| alias.to_lowercase() == lower)
                        .map(|(_, spec)| spec)
                });
                if let Some(coord) = spec.and_then(catalog_library_coordinate) {
                    coordinates.push((
                        format!("bundles.{bundle_name}").to_lowercase(),
                        coord.to_lowercase(),
                    ));
                }
            }
        }
    }

    coordinates
}

fn normalize_catalog_alias(value: &str) -> String {
    value
        .chars()
        .map(|c| {
            if c == '-' || c == '_' {
                '.'
            } else {
                c.to_ascii_lowercase()
            }
        })
        .collect()
}

/// 收集构建脚本中以 `libs.<alias>` 形式引用到的 catalog 坐标。
fn referenced_catalog_coordinates<'a>(
    builds: &[String],
    catalog_libraries: &'a [(String, String)],
) -> Vec<&'a str> {
    if catalog_libraries.is_empty() {
        return Vec::new();
    }

    let mut referenced_aliases = BTreeSet::new();
    for content in builds {
        let mut rest = content.as_str();
        while let Some(pos) = rest.find("libs.") {
            rest = &rest[pos + 5..];
            // 支持引号访问器(libs."nukkit-mot" / libs.bundles."mot-suite")与点分/驼峰访问器
            let end = rest
                .find(|c: char| {
                    !(c.is_ascii_alphanumeric()
                        || c == '.'
                        || c == '-'
                        || c == '_'
                        || c == '"'
                        || c == '\'')
                })
                .unwrap_or(rest.len());
            let accessor: String = rest[..end]
                .chars()
                .filter(|c| *c != '"' && *c != '\'')
                .collect();
            let accessor = accessor.trim_matches('.');
            if !accessor.is_empty() {
                referenced_aliases.insert(normalize_catalog_alias(accessor));
            }
            rest = &rest[end..];
        }
    }

    // 支持 `libs.mot.get()` / `libs.mot.orNull` 等访问器后缀:以 `别名.` 前缀匹配,
    // 同一段引用命中多个别名时取最长匹配,避免子别名误带出父别名依赖。
    // 除点分形式(nukkit.mot)外同时匹配紧凑形式(nukkitmot),兼容 `libs.nukkitMot` 驼峰访问器。
    let normalized_libraries: Vec<(String, String)> = catalog_libraries
        .iter()
        .map(|(alias, _)| {
            let dot_form = normalize_catalog_alias(alias);
            // bundles 键保留 `bundles.` 分段,仅压缩 bundle 名内部的点,避免与 libs.bundles.* 访问器错位
            let compact_form = match dot_form.strip_prefix("bundles.") {
                Some(bundle_name) => format!("bundles.{}", bundle_name.replace('.', "")),
                None => dot_form.replace('.', ""),
            };
            (dot_form, compact_form)
        })
        .collect();
    let mut matched_aliases = BTreeSet::new();
    for accessor in &referenced_aliases {
        if let Some((best_alias, _)) = normalized_libraries
            .iter()
            .filter(|(dot_form, compact_form)| {
                [dot_form.as_str(), compact_form.as_str()]
                    .iter()
                    .any(|form| {
                        !form.is_empty()
                            && (accessor == form
                                || accessor
                                    .strip_prefix(form)
                                    .is_some_and(|rest| rest.starts_with('.')))
                    })
            })
            .max_by_key(|(dot_form, _)| dot_form.len())
        {
            matched_aliases.insert(best_alias.clone());
        }
    }

    catalog_libraries
        .iter()
        .filter(|(alias, _)| matched_aliases.contains(&normalize_catalog_alias(alias)))
        .map(|(_, coord)| coord.as_str())
        .collect()
}

fn is_foreign_runtime(group: &str, artifact: &str) -> bool {
    matches!(
        (group, artifact),
        ("org.bukkit", "bukkit" | "bukkit-api")
            | ("org.spigotmc", "spigot" | "spigot-api")
            | (
                "io.papermc" | "io.papermc.paper" | "com.destroystokyo.paper",
                "paper-api"
            )
            | ("com.velocitypowered", "velocity-api")
            | ("dev.waterdog.waterdogpe", "waterdog" | "waterdogpe")
    )
}

fn foreign_coordinate(coordinate: &str) -> bool {
    let mut parts = coordinate.split(':');
    matches!((parts.next(), parts.next()), (Some(group), Some(artifact)) if is_foreign_runtime(group, artifact))
}

fn foreign_gradle_map(arguments: &str) -> bool {
    let mut group = "";
    let mut name = "";
    for pair in arguments.split(',') {
        let Some((key, value)) = pair.split_once([':', '=']) else {
            break;
        };
        let value = value.trim();
        if !value.starts_with(['\'', '"']) {
            continue;
        }
        let value = value.trim_matches(['\'', '"']);
        match key.trim() {
            "group" => group = value,
            "name" => name = value,
            _ => {}
        }
    }
    is_foreign_runtime(group, name)
}

fn declares_foreign_maven_runtime(pom: &str) -> bool {
    // 依赖管理、构建插件和排除项中也可能出现完全相同的坐标。
    static INDIRECT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?sx)
            <dependencymanagement\s*> .*? </dependencymanagement\s*>
          | <plugins\s*> .*? </plugins\s*>
          | <exclusions\s*> .*? </exclusions\s*>
        ",
        )
        .expect("valid Maven indirect dependency pattern")
    });
    static DEPENDENCY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?s)<dependency\s*>(.*?)</dependency\s*>")
            .expect("valid Maven dependency pattern")
    });
    let direct = INDIRECT.replace_all(pom, "");
    DEPENDENCY.captures_iter(&direct).any(|dep| {
        let field = |open: &str, close: &str| {
            dep[1]
                .split_once(open)
                .and_then(|(_, rest)| rest.split_once(close))
                .map_or("", |(value, _)| value.trim())
        };
        field("<scope>", "</scope>") != "test"
            && is_foreign_runtime(
                field("<groupid>", "</groupid>"),
                field("<artifactid>", "</artifactid>"),
            )
    })
}

/// 只有直接声明的运行时依赖可以触发旧记录删除。排除规则、仓库地址和普通字符串不算。
fn declares_foreign_runtime(builds: &[String], libraries: &[(String, String)]) -> bool {
    static GRADLE: LazyLock<Regex> = LazyLock::new(|| {
        let config = "(?:compileonlyapi|compileonly|compile|implementation|api|runtimeonly|providedcompile|provided)";
        let pair = r#"\w+ \s* [:=] \s* (?:["'][^"'\r\n]*["']|[\w.]+)"#;
        Regex::new(&format!(
            r#"(?mx)
            (?:^|[;{{}}]) \s* (?:dependencies\s*\.\s*)?
            (?: {config} \b \s* \(? | add \b \s* \(? \s* ["']{config}["'] \s* , ) \s*
            (?: ["']+(?P<coord>[^"'\r\n]+)["']+
              | (?P<alias>libs\.[\w."'\-]+)
              | (?P<map>{pair}(?:\s*,\s*{pair})+)
            )
        "#
        ))
        .expect("valid Gradle dependency pattern")
    });
    let mut aliases = Vec::new();
    for build in builds {
        if build.trim_start().starts_with('<') {
            if declares_foreign_maven_runtime(build) {
                return true;
            }
            continue;
        }
        for declaration in GRADLE.captures_iter(build) {
            if declaration
                .name("coord")
                .is_some_and(|c| foreign_coordinate(c.as_str()))
                || declaration.name("map").is_some_and(|args| {
                    !build[args.end()..].trim_start().starts_with('+')
                        && foreign_gradle_map(args.as_str())
                })
            {
                return true;
            }
            if let Some(alias) = declaration.name("alias") {
                aliases.push(alias.as_str().to_string());
            }
        }
    }
    referenced_catalog_coordinates(&aliases, libraries)
        .into_iter()
        .any(foreign_coordinate)
}

struct TargetInputs<'a> {
    topics: &'a [String],
    is_submodule: bool,
    manifest_paths: &'a [String],
    module_builds: &'a [String],
    root_builds: &'a [String],
    catalog_toml: Option<&'a str>,
}

#[derive(Debug, PartialEq, Eq)]
enum MissingTarget {
    ForeignRuntime,
    InsufficientEvidence,
}

fn clean_builds(builds: &[String]) -> Vec<String> {
    builds
        .iter()
        .map(|build| clean_build(build).to_lowercase())
        .collect()
}

fn resolve_module_targets(input: TargetInputs) -> Result<TargetDetection, MissingTarget> {
    let (mut targets, mut confidence) = manifest_implied_targets(input.manifest_paths);
    let builds = clean_builds(input.module_builds);
    if !input.is_submodule {
        let (topics, level) = detect_targets_from_topics(input.topics);
        targets.extend(topics);
        confidence.promote(level);
        for content in builds.iter().chain(&clean_builds(input.root_builds)) {
            merge_build_targets(content, &mut targets, &mut confidence);
        }
        if let Some(catalog) = input.catalog_toml {
            let active = catalog
                .lines()
                .map(|line| line.split('#').next().unwrap_or_default())
                .collect::<Vec<_>>()
                .join("\n");
            merge_build_targets(&active.to_lowercase(), &mut targets, &mut confidence);
        }
    } else {
        let libraries = input
            .catalog_toml
            .map(catalog_library_coordinates)
            .unwrap_or_default();
        let mut declared = BTreeSet::new();
        for content in &builds {
            merge_build_targets(content, &mut declared, &mut confidence);
        }
        for coord in referenced_catalog_coordinates(&builds, &libraries) {
            merge_build_targets(coord, &mut declared, &mut confidence);
        }
        // 共享子工程不会抵消显式的平台依赖。本地 jar 的内容仍然无法从构建脚本确认。
        let local_jar = builds.iter().any(|s| {
            contains_any(
                s,
                &[
                    "files(",
                    "files (",
                    "filetree(",
                    "filetree (",
                    "<systempath>",
                ],
            )
        });
        if declared.is_empty() && !local_jar && declares_foreign_runtime(&builds, &libraries) {
            if !input.manifest_paths.iter().any(|path| {
                manifest_filename(path) == "powernukkitx.yml" || is_annotation_manifest_path(path)
            }) {
                return Err(MissingTarget::ForeignRuntime);
            }
            targets.retain(|target| *target == "pnx");
        }
        targets.extend(declared);
        if targets.is_empty() {
            let parents = clean_builds(input.root_builds);
            for content in &parents {
                merge_build_targets(content, &mut targets, &mut confidence);
            }
            for coord in referenced_catalog_coordinates(&parents, &libraries) {
                merge_build_targets(coord, &mut targets, &mut confidence);
            }
        }
    }
    if targets.is_empty() {
        return Err(MissingTarget::InsufficientEvidence);
    }
    Ok(TargetDetection {
        targets: ordered_targets(&targets),
        confidence,
    })
}

fn build_module(
    data: &RepositoryBuild,
    manifest_paths: &[String],
    result: &mut BuildResult,
) -> Result<(), String> {
    let Some(primary_manifest_path) = select_primary_manifest_path(manifest_paths) else {
        return Ok(());
    };
    // 仓库的模块总数决定 ID。更新只读取当前条目，但同模块切换清单时仍按 ID 匹配。
    let stored_manifest = data
        .updating
        .is_some_and(|old| manifest_paths.contains(&old.manifest_path));
    if let Some(old) = data.updating
        && !stored_manifest
        && build_plugin_id(
            &data.repo.full_name,
            primary_manifest_path,
            data.is_multi_module,
        ) != old.id
    {
        return Ok(());
    }
    let module_key = module_key_from_manifest_path(primary_manifest_path);
    let module_prefix = format!("{module_key}/");

    let mut module_builds = Vec::new();
    let mut root_builds = Vec::new();
    let mut catalog_toml = None;

    for path in find_build_file_paths(&data.tree, primary_manifest_path) {
        let content = (data.read_file)(path)
            .map_err(|e| format!("Failed to read build file {}: {}", path, e))?;
        if is_version_catalog_path(path) {
            catalog_toml = Some(content);
        } else if data.is_multi_module
            && !module_key.is_empty()
            && path
                .get(..module_prefix.len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(&module_prefix))
        {
            module_builds.push(content);
        } else {
            root_builds.push(content);
        }
    }

    let detection = match resolve_module_targets(TargetInputs {
        topics: &data.repo.topics,
        is_submodule: data.is_multi_module && !module_key.is_empty(),
        manifest_paths,
        module_builds: &module_builds,
        root_builds: &root_builds,
        catalog_toml: catalog_toml.as_deref(),
    }) {
        Ok(targets) => Some(targets),
        Err(MissingTarget::InsufficientEvidence) if !stored_manifest => return Ok(()),
        Err(MissingTarget::InsufficientEvidence) => None,
        Err(MissingTarget::ForeignRuntime) => {
            debug!(repo = %data.repo.full_name, module = %module_key, "Skipping foreign runtime");
            return Ok(());
        }
    };
    let Some(manifest) = parse_manifest_group(data, manifest_paths)? else {
        return Ok(());
    };
    // 仅可解析的清单允许因运行时证据不足保留历史记录。
    match detection {
        Some(targets) => result
            .plugins
            .push(nukkit_yml_to_plugin(data, manifest, targets)),
        None => result.unresolved_manifests.push(manifest.0),
    }
    Ok(())
}

fn slugify_segment(value: &str) -> String {
    let mut slug = String::new();
    let mut last_was_dash = false;

    for ch in value.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() {
            slug.push(lower);
            last_was_dash = false;
        } else if !last_was_dash {
            slug.push('-');
            last_was_dash = true;
        }
    }

    slug.trim_matches('-').to_string()
}

fn build_plugin_id(full_name: &str, manifest_path: &str, is_multi_module: bool) -> String {
    if !is_multi_module {
        return full_name.to_string();
    }

    let module_key = module_key_from_manifest_path(manifest_path);
    let suffix = if module_key.is_empty() {
        "root".to_string()
    } else {
        slugify_segment(&module_key)
    };

    format!("{full_name}--{suffix}")
}

pub fn build_plugins_from_nukkit_with_tree(
    repo: &Repository,
    manifest_paths: &[String],
    prefetched_tree: Option<Vec<GitTreeEntry>>,
) -> Result<Vec<Plugin>, String> {
    let options = BuildOptions {
        prefetched_tree,
        ..Default::default()
    };
    Ok(build_plugins(repo, manifest_paths, options)?.plugins)
}

#[derive(Default)]
pub(crate) struct BuildResult {
    pub plugins: Vec<Plugin>,
    pub unresolved_manifests: Vec<String>,
}

struct RepositoryBuild<'a> {
    repo: &'a Repository,
    updating: Option<&'a Plugin>,
    read_file: &'a dyn Fn(&str) -> Result<String, String>,
    context: PostProcessContext<'a>,
    is_multi_module: bool,
    tree: Vec<GitTreeEntry>,
    releases: Vec<Release>,
    readme: String,
    license: License,
    contributors: Vec<Contributor>,
    icon_url: String,
    gallery: Vec<GalleryItem>,
    categories: Vec<String>,
}

fn repository_license(repo: &Repository, default_branch: &str) -> License {
    repo.license.as_ref().map_or_else(
        || License {
            id: "ARR".to_string(),
            name: "All Rights Reserved".to_string(),
            url: String::new(),
        },
        |l| {
            let spdx_id = &l.spdx_id;
            let is_valid_spdx = !spdx_id.is_empty()
                && spdx_id != "NOASSERTION"
                && !spdx_id.starts_with("LicenseRef");

            let url = if let Some(html_url) = &l.html_url {
                html_url.clone()
            } else if is_valid_spdx {
                format!("https://spdx.org/licenses/{}.html", spdx_id)
            } else {
                format!("{}/blob/{}/LICENSE", repo.html_url, default_branch)
            };

            License {
                id: spdx_id.clone(),
                name: l.name.clone(),
                url,
            }
        },
    )
}

pub(crate) fn build_plugins(
    repo: &Repository,
    manifest_paths: &[String],
    mut options: BuildOptions,
) -> Result<BuildResult, String> {
    let mut result = BuildResult::default();
    let Some((owner, repo_name)) = repo.full_name.split_once('/') else {
        debug!(repo = %repo.full_name, "Skip: invalid repo name");
        return Ok(result);
    };
    let manifest_groups = group_manifest_paths(manifest_paths);
    if manifest_groups.is_empty() {
        debug!(repo = %repo.full_name, "Skip: no plugin manifests found");
        return Ok(result);
    }
    let branch = repo.default_branch.as_deref().unwrap_or("main");
    let tree = match options.prefetched_tree.take() {
        Some(tree) => tree,
        None => get_tree(owner, repo_name, branch)?,
    };
    let releases = client()
        .get_releases(owner, repo_name)
        .map_err(|e| format!("Failed to get releases for {}: {}", repo.full_name, e))?;
    let readme = client()
        .get_readme(owner, repo_name)
        .map_err(|e| format!("Failed to get readme for {}: {}", repo.full_name, e))?;
    let categories = detect_categories_with_classifier(repo, &options, |categories| {
        crate::ai::classify_readme_categories(&readme, categories)
    });
    let data = RepositoryBuild {
        repo,
        updating: options.updating,
        read_file: &|path| client().get_file_content(owner, repo_name, path),
        context: PostProcessContext {
            owner,
            repo: repo_name,
            branch,
        },
        is_multi_module: manifest_groups.len() > 1,
        icon_url: find_logo_url(&tree, owner, repo_name, branch)
            .unwrap_or_else(|| repo.owner.avatar_url.clone()),
        gallery: find_gallery_items(&tree, owner, repo_name, branch),
        tree,
        releases,
        readme,
        license: repository_license(repo, branch),
        contributors: client()
            .get_contributors_by_url(&repo.contributors_url)
            .map_err(|e| format!("Failed to get contributors for {}: {}", repo.full_name, e))?,
        categories,
    };

    for group in manifest_groups {
        build_module(&data, &group, &mut result)?;
    }
    Ok(result)
}

/// 按优先级排列模块内的清单候选:plugin.yml > powernukkitx.yml >
/// nukkit.yml > 其他 yml > @PluginMeta 注解源文件;同优先级按路径排序。
fn ordered_manifest_candidates(manifest_group: &[String]) -> Vec<&String> {
    let mut candidates: Vec<&String> = manifest_group.iter().collect();
    candidates.sort_by_key(|path| (manifest_priority(path), path.as_str()));
    candidates
}

fn manifest_priority(path: &str) -> u8 {
    match manifest_filename(path) {
        "plugin.yml" => 0,
        "powernukkitx.yml" => 1,
        "nukkit.yml" => 2,
        _ if is_annotation_manifest_path(path) => 3,
        _ => 4,
    }
}

/// 逐个尝试解析模块内清单,返回第一个可用的。
/// 代码搜索返回的 .java 命中可能包含未标注 @PluginMeta 的类,
/// 因此注解清单必须逐候选尝试而非只取第一个。
fn parse_manifest_group(
    data: &RepositoryBuild,
    manifest_group: &[String],
) -> Result<Option<(String, crate::nukkit::NukkitPluginYml)>, String> {
    let repo_full_name = &data.repo.full_name;
    let mut candidates = 0;
    let mut missing = 0;
    for path in ordered_manifest_candidates(manifest_group) {
        candidates += 1;
        let content = match (data.read_file)(path) {
            Ok(content) => content,
            // 代码搜索/旧缓存给出的候选可能已从仓库删除,换下一个候选即可
            Err(e) if e == "not found" => {
                debug!(repo = %repo_full_name, manifest = %path, "Manifest no longer exists");
                missing += 1;
                continue;
            }
            Err(e) => return Err(format!("Failed to read manifest {}: {}", path, e)),
        };

        if is_annotation_manifest_path(path) {
            match crate::nukkit::parse_plugin_meta(&content, path) {
                Some(yml) => return Ok(Some((path.clone(), yml))),
                None => {
                    debug!(repo = %repo_full_name, manifest = %path, "No usable @PluginMeta annotation");
                }
            }
        } else {
            match crate::nukkit::NukkitPluginYml::from_str(&content) {
                Ok(yml) => return Ok(Some((path.clone(), yml))),
                Err(e) => {
                    debug!(repo = %repo_full_name, manifest = %path, error = %e, "Failed to parse manifest");
                }
            }
        }
    }

    // 树里还列着清单、内容却全部 404:更可能是 tree/contents 之间的竞态,
    // 按瞬态错误处理,让 update 保留旧记录、下一轮再判定删除。
    if candidates > 0 && missing == candidates {
        return Err(format!(
            "Manifest contents not found for {}",
            repo_full_name
        ));
    }

    Ok(None)
}

fn is_placeholder(s: &str) -> bool {
    // Detect unresolved placeholders like ${project.name} or @project.name@
    let trimmed = s.trim();
    (trimmed.starts_with("${") && trimmed.ends_with('}') && trimmed.len() > 3)
        || (trimmed.starts_with('@') && trimmed.ends_with('@') && trimmed.len() > 2)
}

fn resolve_authors(repo: &Repository, contributors: &[Contributor]) -> Vec<Author> {
    if !contributors.is_empty() {
        return contributors
            .iter()
            .map(|contributor| Author {
                name: contributor.login.clone(),
                url: contributor.html_url.clone(),
                avatar_url: contributor.avatar_url.clone(),
            })
            .collect();
    }

    vec![Author {
        name: repo.owner.login.clone(),
        url: repo.owner.html_url.clone(),
        avatar_url: repo.owner.avatar_url.clone(),
    }]
}

/// 判断 jar 文件名主干是否以 `name` 开头且落在词边界上
/// (避免 "Coin" 误匹配 "CoinSystem")。
fn jar_name_matches(stem: &str, name: &str) -> bool {
    let stem = stem.to_lowercase();
    let name = name.trim().to_lowercase();
    if name.is_empty() {
        return false;
    }
    match stem.strip_prefix(&name) {
        Some(rest) => rest.is_empty() || rest.starts_with(['-', '_', '.', ' ']),
        None => false,
    }
}

/// 宽松匹配「名称 + 平台词后缀」的连写产物名(如 `MyPluginNukkit` 对应 `MyPlugin`):
/// 仅放宽紧跟已知平台词(后可跟数字版本)的形式,避免 `Foo` 误认领 `FooBar` 同前缀产物。
fn jar_name_matches_platform_suffix(stem: &str, name: &str) -> bool {
    const PLATFORM_WORDS: &[&str] = &[
        "powernukkitx",
        "powernukkit",
        "nukkitmot",
        "nukkitx",
        "nukkit",
        "nkmot",
        "nkx",
        "pnx",
        "lumi",
    ];
    let compact_name: String = name
        .trim()
        .to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    if compact_name.is_empty() {
        return false;
    }
    let first_part = stem
        .split(|c: char| !c.is_ascii_alphanumeric())
        .next()
        .unwrap_or("")
        .to_lowercase();
    let Some(rest) = first_part.strip_prefix(&compact_name) else {
        return false;
    };
    PLATFORM_WORDS.iter().any(|word| {
        rest.strip_prefix(word).is_some_and(|after| {
            after.is_empty() || after.chars().next().is_some_and(|c| c.is_ascii_digit())
        })
    })
}

fn jar_owner_name_matches(stem: &str, name: &str) -> bool {
    jar_name_matches(stem, name) || jar_name_matches_platform_suffix(stem, name)
}

/// 提取 GitHub digest 字段中的 sha256 hex("sha256:<64 位十六进制>")。
/// 未知算法、缺失或格式异常返回 None,不影响索引其余字段。
fn sha256_from_digest(digest: Option<&str>) -> Option<String> {
    let hex = digest?.strip_prefix("sha256:")?.to_lowercase();
    if hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(hex)
    } else {
        None
    }
}

/// 从 jar 文件名主干提取展示名:匹配到的名称前缀之后的版本部分,
/// 如 "Radio-1.2.0-SNAPSHOT" + "Radio" -> "1.2.0-SNAPSHOT";提取不出则回退主干。
fn jar_display_name(stem: &str, names: &[&str]) -> String {
    for name in names {
        let lower_stem = stem.to_lowercase();
        let lower_name = name.trim().to_lowercase();
        if let Some(rest) = lower_stem.strip_prefix(&lower_name)
            && (rest.is_empty() || rest.starts_with(['-', '_', '.', ' ']))
        {
            let cut = stem.len() - rest.len();
            let display = stem[cut..].trim_start_matches(['-', '_', '.', ' ']);
            if !display.is_empty() {
                return display.to_string();
            }
        }
    }
    stem.to_string()
}

/// 可安装的 jar:Maven 的 -sources / -javadoc 附件不是插件,面板装上即坏。
pub(crate) fn is_installable_jar(filename: &str) -> bool {
    let lower = filename.to_lowercase();
    lower.ends_with(".jar")
        && !lower
            .strip_suffix(".jar")
            .is_some_and(|stem| stem.ends_with("-sources") || stem.ends_with("-javadoc"))
}

fn jar_stem(filename: &str) -> &str {
    let cut = filename.len().saturating_sub(4);
    match (filename.get(..cut), filename.get(cut..)) {
        (Some(stem), Some(ext)) if ext.eq_ignore_ascii_case(".jar") => stem,
        _ => filename,
    }
}

/// 分隔符分词,用于模块/目标名匹配:保留完整单词,
/// 避免 "Coin" 误匹配另一个模块的 "CoinSystem"。
fn jar_tokens(value: &str) -> Vec<String> {
    value
        .to_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty())
        .map(str::to_string)
        .collect()
}

/// 平台词检测用分词,额外按 CamelCase 切开:
/// "ShitBotSpigot" -> shit/bot/spigot,"PlanFabric" -> plan/fabric。
/// 只用于判断“是不是别的平台”,不用于模块归属。
fn jar_camel_tokens(value: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    for part in value.split(|c: char| !c.is_ascii_alphanumeric()) {
        if part.is_empty() {
            continue;
        }
        tokens.push(part.to_ascii_lowercase());
        let chars: Vec<char> = part.chars().collect();
        let mut start = 0;
        for index in 1..chars.len() {
            let prev = chars[index - 1];
            if chars[index].is_uppercase() && (prev.is_lowercase() || prev.is_ascii_digit()) {
                tokens.push(
                    chars[start..index]
                        .iter()
                        .collect::<String>()
                        .to_ascii_lowercase(),
                );
                start = index;
            }
        }
        if start > 0 {
            tokens.push(
                chars[start..]
                    .iter()
                    .collect::<String>()
                    .to_ascii_lowercase(),
            );
        }
    }
    tokens
}

/// 模块目录按完整词匹配，不能把 Nukkit-MOT 中的 Nukkit 当成兄弟模块的目录标识。
fn jar_matches_tokens(stem: &str, aliases: &[String]) -> bool {
    let stem_tokens = jar_tokens(stem);
    aliases.iter().any(|alias| {
        if alias == "nukkit" && jar_matches_target(stem, "nkmot") {
            return false;
        }
        let expected = jar_tokens(alias);
        !expected.is_empty() && expected.iter().all(|part| stem_tokens.contains(part))
    })
}

fn module_jar_tokens(manifest_path: &str) -> Vec<String> {
    module_key_from_manifest_path(manifest_path)
        .split('/')
        .filter(|segment| segment.len() >= 4)
        .map(|segment| segment.to_lowercase())
        .collect()
}

/// 短目录名(如 `mot`,长度 <4 未进 module_jar_tokens)模块的产物若以目录名开头命名
/// (`mot-1.0.jar`),用于在 module_tokens 为空时兜底通过归属门禁/CI 回退。
/// 要求前缀紧跟分隔符,避免 `api` 误认领 `Foo-api` 之类伴随包。
fn jar_matches_short_module_key(stem: &str, module_key: &str) -> bool {
    module_key
        .rsplit('/')
        .next()
        .filter(|segment| !segment.is_empty() && segment.len() < 4)
        .is_some_and(|segment| jar_name_matches(stem, segment))
}

/// 去掉 jar 主干开头的插件/仓库名前缀,剩余部分用于判断平台变体词(如 `-Lumi` / `-NukkitMOT`)。
/// 优先剥离最长的匹配前缀,避免插件名本身含 Nukkit/Lumi 等词时被误判成目标变体。
fn jar_variant_suffix_stem<'a>(stem: &'a str, names: &[&str]) -> &'a str {
    let mut best_rest = stem;
    for name in names {
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        if stem
            .get(..name.len())
            .is_some_and(|p| p.eq_ignore_ascii_case(name))
            && let Some(rest) = stem.get(name.len()..)
            && (rest.is_empty()
                || rest.starts_with(['-', '_', '.', ' '])
                || jar_name_matches_platform_suffix(stem, name))
            && rest.len() < best_rest.len()
        {
            best_rest = rest;
        }
    }
    best_rest
}

/// 平台词与 JAR 主干匹配:额外按 CamelCase 拆词并识别连写形式,
/// 使 `NukkitMOT` 命中 `nkmot`、`ShitBotNukkit` 命中 `nukkit`;`PowerNukkit(X)`
/// 不会被拆出的 `nukkit` 片段误判为 `nkx` 变体。
fn jar_matches_target(stem: &str, target: &str) -> bool {
    let compact: String = stem
        .to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    let tokens = jar_camel_tokens(stem);
    match target {
        "nkmot" => compact.contains("nukkitmot") || compact.contains("nkmot"),
        "nkx" => {
            !compact.contains("nukkitmot")
                && !compact.contains("nkmot")
                && !compact.contains("powernukkit")
                && tokens
                    .iter()
                    .any(|t| matches!(t.as_str(), "nkx" | "nukkitx" | "nukkit" | "nk"))
        }
        "pnx" => {
            compact.contains("powernukkit")
                || tokens
                    .iter()
                    .any(|t| matches!(t.as_str(), "pnx" | "powernukkitx" | "powernukkit"))
        }
        "lumi" => tokens.iter().any(|t| t == "lumi"),
        _ => false,
    }
}

/// 明显属于其他平台(Spigot/Fabric/... )的产物,不应挂到 Nukkit 系条目上。
const FOREIGN_PLATFORM_TOKENS: &[&str] = &[
    "bukkit",
    "spigot",
    "paper",
    "folia",
    "fabric",
    "forge",
    "neoforge",
    "velocity",
    "bungee",
    "bungeecord",
    "sponge",
    "hytale",
    "minestom",
    "waterdog",
    "waterdogpe",
];

fn is_foreign_platform_jar(stem: &str, own_names: &[String]) -> bool {
    let tokens = jar_camel_tokens(stem);
    FOREIGN_PLATFORM_TOKENS.iter().any(|platform| {
        // 插件或仓库名里本身带平台词时不能据此判定归属
        // (例如名为 PaperChat 的 Nukkit 插件)
        tokens.iter().any(|token| token == platform)
            && !own_names.iter().any(|name| name == platform)
    })
}

/// 明确的运行时依赖/引擎 jar,不是插件本体。
/// 仅在某 release 已有其它平台产物被剔除、且只剩这类文件时,才判定该
/// release 对本模块没有可安装产物;仅仅文件名不同(如 BlockHunt)不算。
const AUXILIARY_JAR_TOKENS: &[&str] = &["engine", "lib", "libs", "library", "dependencies", "deps"];

fn is_auxiliary_jar(stem: &str) -> bool {
    let tokens = jar_tokens(stem);
    AUXILIARY_JAR_TOKENS
        .iter()
        .any(|token| tokens.iter().any(|part| part == token))
}

/// 服务端运行时本体的文件名(而非插件):匹配 `nukkit-mot` 这类本体名,以及
/// `nukkit-mot-1.26.70` / `Lumi_1.6` 这类紧跟版本号的形式;`nukkit-helper` 之类
/// 以字母后缀开头的插件名不误伤。插件/仓库本身就叫该名字时除外。
fn is_server_runtime_jar(stem: &str, plugin_name: &str, repo_name: &str) -> bool {
    const SERVER_RUNTIME_JAR_BASES: &[&str] = &[
        "powernukkitx",
        "powernukkit",
        "nukkit-mot",
        "nukkit_mot",
        "nukkitx",
        "nukkit",
        "nkmot",
        "lumi",
    ];
    let lower = stem.to_ascii_lowercase();
    let matched_base = SERVER_RUNTIME_JAR_BASES.iter().find(|base| {
        let Some(rest) = lower.strip_prefix(*base) else {
            return false;
        };
        let mut chars = rest.chars();
        match chars.next() {
            None => true,
            Some('-' | '_') => chars.next().is_some_and(|c| c.is_ascii_digit()),
            _ => false,
        }
    });
    let Some(base) = matched_base else {
        return false;
    };

    let is_own_name = |name: &str| {
        let name = name.trim();
        name.eq_ignore_ascii_case(stem) || name.eq_ignore_ascii_case(base)
    };
    !is_own_name(plugin_name) && !is_own_name(repo_name)
}

const PREFIXED_PLUGIN_JAR_SCORE: u8 = 3;

pub(crate) struct JarContext<'a> {
    pub plugin_name: &'a str,
    pub repo_name: &'a str,
    pub manifest_path: &'a str,
    pub targets: &'a [String],
    pub is_multi_module: bool,
}

impl JarContext<'_> {
    fn accepts_variant(&self, stem: &str) -> bool {
        // 单模块仍展示各平台构建。多模块中的普通 Nukkit/NKX 产物可供 MOT 使用。
        if !self.is_multi_module {
            return true;
        }
        let suffix = jar_variant_suffix_stem(stem, &[self.plugin_name, self.repo_name]);
        !["nkmot", "pnx", "lumi"]
            .iter()
            .any(|t| jar_matches_target(suffix, t))
            || self.targets.iter().any(|t| jar_matches_target(suffix, t))
    }

    fn matches_name(&self, stem: &str) -> bool {
        let module = module_key_from_manifest_path(self.manifest_path);
        jar_owner_name_matches(stem, self.plugin_name)
            || ((!self.is_multi_module || module.is_empty())
                && jar_owner_name_matches(stem, self.repo_name))
            || (module_jar_tokens(self.manifest_path).is_empty()
                && jar_matches_short_module_key(stem, &module))
    }

    fn is_named_mot_build(&self, stem: &str, tokens: &[String]) -> bool {
        if self.targets.first().is_none_or(|t| t != "nkmot")
            || !tokens.iter().any(|dir| dir == "nukkit")
        {
            return false;
        }
        let suffix = jar_variant_suffix_stem(stem, &[self.plugin_name, self.repo_name]);
        if suffix == stem || !jar_matches_target(suffix, "nkmot") {
            return false;
        }
        // 仓库名与平台标记之间只允许版本号，避免认领 Suite-Other-Nukkit-MOT。
        static REPO_MOT: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?i)^[-_. ]*(?:v?\d+[\d._-]*[-_. ])?(?:nukkit|nk)[-_. ]?mot(?:[-_. ]|$)")
                .expect("valid repository MOT suffix")
        });
        jar_owner_name_matches(stem, self.plugin_name) || REPO_MOT.is_match(suffix)
    }

    fn filter_module_files(&self, files: &mut Vec<VersionFile>) {
        files.retain(|file| self.accepts_variant(jar_stem(&file.filename)));
        let tokens = module_jar_tokens(self.manifest_path);
        let by_module = |file: &VersionFile| jar_matches_tokens(jar_stem(&file.filename), &tokens);
        let named_mot =
            |file: &VersionFile| self.is_named_mot_build(jar_stem(&file.filename), &tokens);
        if files.iter().any(named_mot) {
            // 插件名能确定归属时保留其通用包，仓库名只在没有插件名匹配时兜底。
            let by_plugin = |file: &VersionFile| {
                jar_owner_name_matches(jar_stem(&file.filename), self.plugin_name)
            };
            if files.iter().any(by_plugin) {
                files.retain(by_plugin);
            } else {
                files.retain(named_mot);
            }
            return;
        }
        if !tokens.is_empty() && files.iter().any(by_module) {
            files.retain(by_module);
            return;
        }
        files.retain(|file| self.matches_name(jar_stem(&file.filename)));
    }

    // 同分保留资产顺序。先确定归属，再比较运行时，避免其他插件仅靠平台词成为主下载。
    fn primary_score(&self, filename: &str) -> u8 {
        let stem = jar_stem(filename);
        let tokens = module_jar_tokens(self.manifest_path);
        if self.is_named_mot_build(stem, &tokens) {
            return 7;
        }
        // NK-MOT 缩写只影响已归属文件的排序，不能靠它认领其他插件。
        let mot_module = tokens.iter().any(|dir| {
            matches!(
                dir.as_str(),
                "nukkit-mot" | "nukkit_mot" | "nukkitmot" | "nk-mot" | "nkmot"
            )
        });
        if jar_matches_tokens(stem, &tokens) || (mot_module && jar_matches_target(stem, "nkmot")) {
            return 6;
        }
        if self
            .targets
            .first()
            .is_some_and(|primary| jar_matches_target(stem, primary))
        {
            return 5;
        }
        if stem.eq_ignore_ascii_case(self.plugin_name.trim())
            || stem.eq_ignore_ascii_case(self.repo_name.trim())
        {
            return 4;
        }
        if jar_name_matches(stem, self.plugin_name) || jar_name_matches(stem, self.repo_name) {
            return PREFIXED_PLUGIN_JAR_SCORE;
        }
        if self
            .targets
            .iter()
            .skip(1)
            .any(|target| jar_matches_target(stem, target))
        {
            return 2;
        }
        1
    }
}

fn compose_motci_snapshot(build: &JenkinsBuildInfo, context: &JarContext) -> Option<Version> {
    let own_names: Vec<String> = jar_camel_tokens(context.plugin_name)
        .into_iter()
        .chain(jar_camel_tokens(context.repo_name))
        .collect();
    let mut files: Vec<_> = build
        .artifacts
        .iter()
        .filter(|(filename, _)| {
            let stem = jar_stem(filename);
            is_installable_jar(filename)
                && !is_server_runtime_jar(stem, context.plugin_name, context.repo_name)
                && !is_foreign_platform_jar(stem, &own_names)
        })
        .map(|(filename, relative_path)| VersionFile {
            filename: filename.clone(),
            url: artifact_url(&build.job_url, build.build_number, relative_path),
            size: 0,
            primary: false,
            sha256: None,
        })
        .collect();

    if context.is_multi_module {
        context.filter_module_files(&mut files);
    }
    files.sort_by_key(|file| std::cmp::Reverse(context.primary_score(&file.filename)));
    let first = files.first_mut()?;
    first.primary = true;
    let name = jar_display_name(
        jar_stem(&first.filename),
        &[context.plugin_name, context.repo_name],
    );
    Some(Version {
        version: format!("ci-{}", build.build_number),
        name,
        prerelease: true,
        changelog: String::new(),
        files,
        downloads: 0,
        published_at: build.timestamp / 1000,
    })
}

/// 按发布时间倒序。GitHub releases 列表按创建顺序返回,不等于发布时间顺序。
fn sort_versions_newest_first(versions: &mut [Version]) {
    versions.sort_by(|a, b| b.published_at.cmp(&a.published_at));
}

fn release_primary(files: &[VersionFile], context: &JarContext) -> usize {
    let mut primary = 0;
    let mut primary_score = 0;
    for (index, file) in files.iter().enumerate() {
        let score = context.primary_score(&file.filename);
        if score > primary_score {
            primary = index;
            primary_score = score;
        }
    }

    // MOT 条目里,同名同版本的普通 jar 优先于明确标记为 NKX 的变体。
    if primary_score == PREFIXED_PLUGIN_JAR_SCORE
        && context
            .targets
            .first()
            .is_some_and(|target| target == "nkmot")
        && let Some((stem, suffix)) = jar_stem(&files[primary].filename).rsplit_once('-')
        && (suffix.eq_ignore_ascii_case("nkx") || suffix.eq_ignore_ascii_case("nukkitx"))
        && let Some(sibling) = files
            .iter()
            .position(|file| jar_stem(&file.filename).eq_ignore_ascii_case(stem))
    {
        return sibling;
    }
    primary
}

pub(crate) fn release_version_files(release: &Release, context: &JarContext) -> Vec<VersionFile> {
    let own_names: Vec<String> = jar_camel_tokens(context.plugin_name)
        .into_iter()
        .chain(jar_camel_tokens(context.repo_name))
        .collect();
    let mut files = Vec::new();
    let mut companions = Vec::new();
    let mut removed_foreign = false;
    let module = module_key_from_manifest_path(context.manifest_path);
    let tokens = module_jar_tokens(context.manifest_path);
    let platform_plugin = !module.is_empty()
        && jar_name_matches_platform_suffix(context.plugin_name, context.repo_name);
    for asset in &release.assets {
        let stem = jar_stem(&asset.name);
        if !is_installable_jar(&asset.name)
            || is_server_runtime_jar(stem, context.plugin_name, context.repo_name)
        {
            continue;
        }
        if is_foreign_platform_jar(stem, &own_names) {
            removed_foreign = true;
            continue;
        }
        let file = VersionFile {
            filename: asset.name.clone(),
            url: asset.browser_download_url.clone(),
            size: asset.size,
            primary: false,
            sha256: sha256_from_digest(asset.digest.as_deref()),
        };
        // 共用仓库名前缀不足以证明归属，只有已知附属包可以跟随平台插件下载。
        if platform_plugin
            && !jar_matches_tokens(stem, &tokens)
            && !context.matches_name(stem)
            && stem.strip_prefix(context.repo_name).is_some_and(|suffix| {
                jar_name_matches(suffix, "api") || jar_name_matches(suffix, "renderer")
            })
            && !TARGET_IDS
                .iter()
                .any(|target| jar_matches_target(stem, target))
        {
            companions.push(file);
        } else {
            files.push(file);
        }
    }
    if context.is_multi_module || !module.is_empty() {
        context.filter_module_files(&mut files);
    }
    if files.is_empty() {
        return files;
    }
    let primary = release_primary(&files, context);
    if removed_foreign
        && context.primary_score(&files[primary].filename) == 1
        && files
            .iter()
            .all(|file| is_auxiliary_jar(jar_stem(&file.filename)))
    {
        return Vec::new();
    }
    // 前端用 files[0] 兜底，其他文件保持原始顺序。
    files[..=primary].rotate_right(1);
    files[0].primary = true;
    files.extend(companions);
    files
}

fn plugin_versions(data: &RepositoryBuild, jars: &JarContext) -> Vec<Version> {
    let repo = data.repo;
    // Build versions from releases;草稿 release 没有发布时间,也不可安装。
    // GitHub 返回顺序不是发布时间顺序,这里统一按 published_at 倒序。
    let mut versions: Vec<Version> = data
        .releases
        .iter()
        .filter(|release| !release.draft)
        .filter_map(|release| {
            let files = release_version_files(release, jars);

            if files.is_empty() {
                debug!(
                    repo = %repo.full_name,
                    release = %release.tag_name,
                    "Skipping release without installable .jar assets"
                );
                return None;
            }

            Some(Version {
                version: release.tag_name.clone(),
                name: release
                    .name
                    .clone()
                    .unwrap_or_else(|| release.tag_name.clone()),
                prerelease: release.prerelease,
                changelog: release.body.clone().unwrap_or_default(),
                files,
                downloads: 0,
                published_at: parse_timestamp(&release.published_at),
            })
        })
        .collect();
    // motci CI 快照:GitHub 数据为准,motci 命中的仓库追加一条快照下载版本
    if let Some(build) = crate::jenkins::jenkins_index().get(&repo.full_name)
        && let Some(snapshot) = compose_motci_snapshot(build, jars)
        && versions.iter().all(|v| v.version != snapshot.version)
    {
        debug!(
            repo = %repo.full_name,
            version = %snapshot.version,
            "Attached motci snapshot version"
        );
        versions.push(snapshot);
    }
    // 快照也参与排序,最终 versions 始终按发布时间倒序。
    sort_versions_newest_first(&mut versions);

    versions
}

fn plugin_dependencies(yml: &crate::nukkit::NukkitPluginYml) -> Vec<Dependency> {
    let mut all_dependencies: Vec<Dependency> = yml
        .depend
        .iter()
        .map(|name| Dependency {
            plugin_id: name.clone(),
            version_range: String::new(),
            dependency_type: "required".to_string(),
        })
        .collect();

    all_dependencies.extend(yml.softdepend.iter().map(|name| Dependency {
        plugin_id: name.clone(),
        version_range: String::new(),
        dependency_type: "optional".to_string(),
    }));

    all_dependencies
}

fn nukkit_yml_to_plugin(
    data: &RepositoryBuild,
    (manifest_path, yml): (String, crate::nukkit::NukkitPluginYml),
    target_detection: TargetDetection,
) -> Plugin {
    let repo = data.repo;
    let repo_name = data.context.repo;
    let (processed_readme, mut gallery) = process_readme(&data.readme, &data.context, &data.tree);
    gallery.extend_from_slice(&data.gallery);
    let plugin_name = if is_placeholder(&yml.name) || yml.name.trim().is_empty() {
        repo_name.to_string()
    } else {
        yml.name.trim().to_string()
    };
    let jars = JarContext {
        plugin_name: &plugin_name,
        repo_name,
        manifest_path: &manifest_path,
        targets: &target_detection.targets,
        is_multi_module: data.is_multi_module,
    };
    let versions = plugin_versions(data, &jars);
    let api_version = yml
        .api
        .primary()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty() && !is_placeholder(v))
        .unwrap_or_else(|| "unknown".to_string());

    let summary = match yml.description.as_deref().map(str::trim) {
        Some(text) if !text.is_empty() && !is_placeholder(text) => text.to_string(),
        _ => repo
            .description
            .clone()
            .unwrap_or_default()
            .trim()
            .to_string(),
    };

    Plugin {
        id: build_plugin_id(&repo.full_name, &manifest_path, data.is_multi_module),
        name: plugin_name,
        source: repo.html_url.clone(),
        targets: target_detection.targets.clone(),
        primary_target: target_detection
            .targets
            .first()
            .cloned()
            .unwrap_or_default(),
        manifest_path,
        detection_confidence: target_detection.confidence.as_str().to_string(),
        summary,
        description: processed_readme,
        authors: resolve_authors(repo, &data.contributors),
        categories: data.categories.clone(),
        license: data.license.clone(),
        links: yml.website.as_ref().map(|w| Links {
            homepage: w.clone(),
            wiki: String::new(),
            discord: String::new(),
        }),
        downloads: 0,
        stars: repo.stargazers_count,
        created_at: parse_timestamp(&repo.created_at),
        updated_at: project_updated_timestamp(repo, &data.releases),
        icon_url: data.icon_url.clone(),
        gallery,
        versions,
        api_version,
        server_version: String::new(),
        dependencies: plugin_dependencies(&yml),
        pending: false,
        preserved_fields: Default::default(),
    }
}

fn detect_categories_with_classifier<F>(
    repo: &Repository,
    options: &BuildOptions,
    classify_readme_categories: F,
) -> Vec<String>
where
    F: FnOnce(&[&str]) -> Vec<String>,
{
    let topic_categories = categories_from_topics(&repo.topics);

    if options.updating.is_none() && crate::ai::category_classification_enabled() {
        let ai_categories = classify_readme_categories(CATEGORIES);
        return combine_categories(topic_categories, ai_categories);
    }

    topic_categories
}

fn categories_from_topics(topics: &[String]) -> Vec<String> {
    topics
        .iter()
        .filter_map(|topic| {
            let normalized = topic.strip_prefix("nukkit-").unwrap_or(topic);
            if CATEGORIES.contains(&normalized) {
                Some(normalized.to_string())
            } else {
                None
            }
        })
        .collect()
}

fn combine_categories(topic_categories: Vec<String>, ai_categories: Vec<String>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    topic_categories
        .into_iter()
        .chain(ai_categories)
        .filter(|category| seen.insert(category.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{
        BuildOptions, JarContext, MissingTarget, TargetInputs, build_plugin_id,
        categories_from_topics, combine_categories, compose_motci_snapshot,
        detect_categories_with_classifier, detect_targets_from_build_content,
        detect_targets_from_topics, find_build_file_paths, group_manifest_paths,
        is_annotation_manifest_path, is_plugin_manifest_path, is_server_runtime_jar,
        jar_display_name, jar_matches_target, jar_name_matches, manifest_implied_targets,
        module_key_from_manifest_path, ordered_manifest_candidates, parse_timestamp,
        project_updated_timestamp, release_version_files, resolve_authors, resolve_module_targets,
        select_primary_manifest_path, sha256_from_digest, sort_versions_newest_first,
    };
    use crate::github::{Contributor, GitTreeEntry, Owner, Release, ReleaseAsset, Repository};
    use crate::jenkins::JenkinsBuildInfo;
    use crate::plugin::{Plugin, Version};

    fn existing_plugin(path: &str) -> Plugin {
        serde_json::from_value(serde_json::json!({
            "id": build_plugin_id("owner/repo", path, true),
            "name": "Game",
            "source": "https://github.com/owner/repo",
            "manifest_path": path,
        }))
        .unwrap()
    }

    fn motci_build(job_url: &str, artifacts: &[(&str, &str)]) -> JenkinsBuildInfo {
        JenkinsBuildInfo {
            job_url: job_url.to_string(),
            build_number: 60,
            timestamp: 1_777_593_600_000,
            artifacts: artifacts
                .iter()
                .map(|(f, p)| ((*f).to_string(), (*p).to_string()))
                .collect(),
        }
    }

    fn repo_with_dates(updated_at: &str, pushed_at: &str) -> Repository {
        Repository {
            id: 1,
            full_name: "owner/repo".to_string(),
            name: "repo".to_string(),
            description: None,
            html_url: "https://github.com/owner/repo".to_string(),
            stargazers_count: 0,
            forks_count: 0,
            created_at: "2019-01-01T00:00:00Z".to_string(),
            updated_at: updated_at.to_string(),
            pushed_at: pushed_at.to_string(),
            owner: Owner {
                login: "owner".to_string(),
                avatar_url: String::new(),
                html_url: String::new(),
            },
            license: None,
            topics: Vec::new(),
            is_template: false,
            fork: false,
            archived: false,
            default_branch: Some("main".to_string()),
            contributors_url: String::new(),
            parent: None,
            private: false,
        }
    }

    fn release_published_at(published_at: &str) -> Release {
        Release {
            id: 1,
            tag_name: "v1.0.0".to_string(),
            name: None,
            body: None,
            prerelease: false,
            draft: false,
            created_at: published_at.to_string(),
            published_at: published_at.to_string(),
            assets: Vec::new(),
        }
    }

    #[test]
    fn sha256_from_digest_accepts_known_shape_only() {
        let hex = "a".repeat(64);
        assert_eq!(
            sha256_from_digest(Some(&format!("sha256:{hex}"))),
            Some(hex.clone())
        );
        // 大写 hex 归一为小写
        let upper: String = hex.to_uppercase();
        assert_eq!(
            sha256_from_digest(Some(&format!("sha256:{upper}"))),
            Some(hex.clone())
        );
        assert_eq!(
            sha256_from_digest(Some("sha1:da39a3ee5e6b4b0d3255bfef95601890afd80709")),
            None
        );
        assert_eq!(sha256_from_digest(Some("sha256:deadbeef")), None);
        assert_eq!(sha256_from_digest(None), None);
    }

    #[test]
    fn motci_snapshot_for_single_module_repo() {
        let build = motci_build(
            "https://motci.cn/job/Radio/",
            &[(
                "Radio-1.2.0-SNAPSHOT.jar",
                "target/Radio-1.2.0-SNAPSHOT.jar",
            )],
        );

        let snapshot = compose_motci_snapshot(
            &build,
            &JarContext {
                plugin_name: "Radio",
                repo_name: "Radio",
                manifest_path: "src/main/resources/plugin.yml",
                targets: &["nkx".to_string()],
                is_multi_module: false,
            },
        )
        .expect("snapshot");

        assert_eq!(snapshot.version, "ci-60");
        assert_eq!(snapshot.name, "1.2.0-SNAPSHOT");
        assert!(snapshot.prerelease);
        assert_eq!(snapshot.published_at, 1_777_593_600);
        assert_eq!(snapshot.downloads, 0);
        assert_eq!(snapshot.files.len(), 1);
        assert_eq!(snapshot.files[0].filename, "Radio-1.2.0-SNAPSHOT.jar");
        assert_eq!(
            snapshot.files[0].url,
            "https://motci.cn/job/Radio/60/artifact/target/Radio-1.2.0-SNAPSHOT.jar"
        );
        assert!(snapshot.files[0].primary);
    }

    #[test]
    fn motci_snapshot_skips_non_jar_artifacts() {
        let build = motci_build(
            "https://motci.cn/job/Foo",
            &[
                ("Foo-1.0.jar", "target/Foo-1.0.jar"),
                ("build.log", "build.log"),
                ("sources.zip", "target/sources.zip"),
            ],
        );

        let snapshot = compose_motci_snapshot(
            &build,
            &JarContext {
                plugin_name: "Foo",
                repo_name: "Foo",
                manifest_path: "src/main/resources/plugin.yml",
                targets: &["nkx".to_string()],
                is_multi_module: false,
            },
        )
        .expect("snapshot");
        assert_eq!(snapshot.files.len(), 1);
        assert_eq!(snapshot.files[0].filename, "Foo-1.0.jar");
    }

    // Maven -sources / -javadoc 附件以 .jar 结尾但不可安装,两条路径都要排除
    #[test]
    fn motci_snapshot_excludes_sources_and_javadoc_jars() {
        let single = motci_build(
            "https://motci.cn/job/Foo",
            &[
                ("Foo-1.0.jar", "target/Foo-1.0.jar"),
                ("Foo-1.0-sources.jar", "target/Foo-1.0-sources.jar"),
                ("Foo-1.0-javadoc.jar", "target/Foo-1.0-javadoc.jar"),
            ],
        );
        let snapshot = compose_motci_snapshot(
            &single,
            &JarContext {
                plugin_name: "Foo",
                repo_name: "Foo",
                manifest_path: "src/main/resources/plugin.yml",
                targets: &["nkx".to_string()],
                is_multi_module: false,
            },
        )
        .expect("snapshot");
        assert_eq!(snapshot.files.len(), 1);
        assert_eq!(snapshot.files[0].filename, "Foo-1.0.jar");

        // 多模块路径:模块标识命中 "Coin-1.0-sources" 时仍必须排除附件
        let multi = motci_build(
            "https://motci.cn/job/Multi",
            &[
                ("Coin-1.0.jar", "Coin/target/Coin-1.0.jar"),
                ("Coin-1.0-sources.jar", "Coin/target/Coin-1.0-sources.jar"),
            ],
        );
        let snapshot = compose_motci_snapshot(
            &multi,
            &JarContext {
                plugin_name: "Coin",
                repo_name: "MultiRepo",
                manifest_path: "coin/src/main/resources/plugin.yml",
                targets: &["nkx".to_string()],
                is_multi_module: true,
            },
        )
        .expect("snapshot");
        assert_eq!(snapshot.files.len(), 1);
        assert_eq!(snapshot.files[0].filename, "Coin-1.0.jar");
    }

    #[test]
    fn motci_snapshot_multi_module_claims_matching_jar_only() {
        let build = motci_build(
            "https://motci.cn/job/Multi",
            &[
                (
                    "DCurrency-1.0.0.jar",
                    "DCurrency/target/DCurrency-1.0.0.jar",
                ),
                ("GameAPI-2.0.jar", "GameAPI/target/GameAPI-2.0.jar"),
            ],
        );

        let snapshot = compose_motci_snapshot(
            &build,
            &JarContext {
                plugin_name: "DCurrency",
                repo_name: "MultiRepo",
                manifest_path: "dcurrency/src/main/resources/plugin.yml",
                targets: &["nkx".to_string()],
                is_multi_module: true,
            },
        )
        .expect("snapshot");
        assert_eq!(snapshot.files.len(), 1);
        assert_eq!(snapshot.files[0].filename, "DCurrency-1.0.0.jar");
        assert_eq!(snapshot.name, "1.0.0");
        assert_eq!(
            snapshot.files[0].url,
            "https://motci.cn/job/Multi/60/artifact/DCurrency/target/DCurrency-1.0.0.jar"
        );
    }

    #[test]
    fn motci_snapshot_multi_module_skips_when_no_artifact_matches() {
        let build = motci_build(
            "https://motci.cn/job/Multi",
            &[("CoinSystem-1.0.jar", "CoinSystem/target/CoinSystem-1.0.jar")],
        );

        assert!(
            compose_motci_snapshot(
                &build,
                &JarContext {
                    plugin_name: "Coin",
                    repo_name: "MultiRepo",
                    manifest_path: "coin/src/main/resources/plugin.yml",
                    targets: &["nkx".to_string()],
                    is_multi_module: true
                }
            )
            .is_none()
        );
    }

    #[test]
    fn motci_snapshot_root_module_falls_back_to_repo_name() {
        let build = motci_build(
            "https://motci.cn/job/Multi",
            &[("MultiRepo-1.0.jar", "MultiRepo/target/MultiRepo-1.0.jar")],
        );

        let snapshot = compose_motci_snapshot(
            &build,
            &JarContext {
                plugin_name: "MultiRepo",
                repo_name: "MultiRepo",
                manifest_path: "src/main/resources/plugin.yml",
                targets: &["nkx".to_string()],
                is_multi_module: true,
            },
        )
        .expect("snapshot");

        assert_eq!(snapshot.files.len(), 1);
        assert!(snapshot.files[0].primary);
    }

    #[test]
    fn motci_snapshot_falls_back_to_plugin_name_when_module_is_not_in_artifact() {
        let build = motci_build(
            "https://motci.cn/job/Multi",
            &[("ShitBotNukkit-1.2.5.jar", "target/ShitBotNukkit-1.2.5.jar")],
        );

        let snapshot = compose_motci_snapshot(
            &build,
            &JarContext {
                plugin_name: "ShitBotNukkit",
                repo_name: "ShitBot",
                manifest_path: "modules/platforms/nukkit/src/main/resources/plugin.yml",
                targets: &["nkmot".to_string()],
                is_multi_module: true,
            },
        )
        .expect("snapshot");

        assert_eq!(snapshot.files[0].filename, "ShitBotNukkit-1.2.5.jar");
    }

    #[test]
    fn motci_snapshot_requires_jar_artifacts() {
        let build = motci_build("https://motci.cn/job/Foo", &[("notes.txt", "notes.txt")]);
        assert!(
            compose_motci_snapshot(
                &build,
                &JarContext {
                    plugin_name: "Foo",
                    repo_name: "Foo",
                    manifest_path: "src/main/resources/plugin.yml",
                    targets: &["nkx".to_string()],
                    is_multi_module: false
                }
            )
            .is_none()
        );
    }

    #[test]
    fn jar_name_matching_respects_word_boundaries() {
        assert!(jar_name_matches("Radio-1.2.0-SNAPSHOT", "Radio"));
        assert!(jar_name_matches("radio_1.0.jar", "Radio"));
        assert!(jar_name_matches("EconomyAPI-2.1.1", "EconomyAPI"));
        assert!(jar_name_matches("Radio", "Radio"));
        assert!(!jar_name_matches("CoinSystem-1.0", "Coin"));
        assert!(!jar_name_matches("MyRadio-1.0", "Radio"));
        assert!(!jar_name_matches("Radio-1.0", ""));
    }

    #[test]
    fn display_name_extracts_version_after_matched_prefix() {
        assert_eq!(
            jar_display_name("Radio-1.2.0-SNAPSHOT", &["Radio"]),
            "1.2.0-SNAPSHOT"
        );
        assert_eq!(
            jar_display_name("EconomyAPI_2.1.1", &["EconomyAPI"]),
            "2.1.1"
        );
        // 前缀不落在边界上时不裁剪,回退整个主干
        assert_eq!(
            jar_display_name("CoinSystem-1.0", &["Coin"]),
            "CoinSystem-1.0"
        );
        // 无任何名称命中时回退整个主干
        assert_eq!(jar_display_name("mystery-1.0", &["Other"]), "mystery-1.0");
    }

    #[test]
    fn authors_use_matching_contributor_avatars() {
        let repo = repo_with_dates("2024-01-01T00:00:00Z", "2024-01-01T00:00:00Z");
        let contributors = vec![Contributor {
            login: "Alice".to_string(),
            avatar_url: "https://avatars.githubusercontent.com/u/1?v=4".to_string(),
            html_url: "https://github.com/Alice".to_string(),
            contributions: 10,
        }];

        let authors = resolve_authors(&repo, &contributors);

        assert_eq!(authors[0].name, "Alice");
        assert_eq!(authors[0].url, "https://github.com/Alice");
        assert_eq!(
            authors[0].avatar_url,
            "https://avatars.githubusercontent.com/u/1?v=4"
        );
    }

    #[test]
    fn authors_fall_back_to_repository_owner_when_contributors_are_empty() {
        let mut repo = repo_with_dates("2024-01-01T00:00:00Z", "2024-01-01T00:00:00Z");
        repo.owner.login = "owner".to_string();
        repo.owner.avatar_url = "https://avatars.githubusercontent.com/u/2?v=4".to_string();
        repo.owner.html_url = "https://github.com/owner".to_string();

        let authors = resolve_authors(&repo, &[]);

        assert_eq!(authors[0].name, "owner");
        assert_eq!(authors[0].url, "https://github.com/owner");
        assert_eq!(
            authors[0].avatar_url,
            "https://avatars.githubusercontent.com/u/2?v=4"
        );
    }

    #[test]
    fn manifest_authors_are_ignored_when_github_contributors_exist() {
        let repo = repo_with_dates("2024-01-01T00:00:00Z", "2024-01-01T00:00:00Z");
        let contributors = vec![
            Contributor {
                login: "Alice".to_string(),
                avatar_url: "https://avatars.githubusercontent.com/u/1?v=4".to_string(),
                html_url: "https://github.com/Alice".to_string(),
                contributions: 10,
            },
            Contributor {
                login: "Bob".to_string(),
                avatar_url: "https://avatars.githubusercontent.com/u/2?v=4".to_string(),
                html_url: "https://github.com/Bob".to_string(),
                contributions: 5,
            },
        ];

        let authors = resolve_authors(&repo, &contributors);

        assert_eq!(authors[0].name, "Alice");
        assert_eq!(authors[1].name, "Bob");
        assert_eq!(authors.len(), 2);
    }

    #[test]
    fn detects_supported_nukkit_markers() {
        let gradle = r#"
            repositories {
                maven { url = uri("https://repo.nukkitx.com/maven-releases/") }
            }

            dependencies {
                compileOnly("cn.nukkit:nukkit:1.0-SNAPSHOT")
            }
        "#;

        let (targets, confidence) = detect_targets_from_build_content(&gradle.to_lowercase());
        assert_eq!(targets.into_iter().collect::<Vec<_>>(), vec!["nkx"]);
        assert_eq!(confidence.as_str(), "high");
    }

    #[test]
    fn does_not_treat_opencollab_repository_as_runtime_target_signal() {
        let pom = r#"
            <repositories>
                <repository>
                    <id>opencollab-snapshot</id>
                    <url>https://repo.opencollab.dev/main/</url>
                </repository>
            </repositories>
        "#;

        let (targets, confidence) = detect_targets_from_build_content(&pom.to_lowercase());
        assert!(targets.is_empty());
        assert_eq!(confidence.as_str(), "low");
    }

    #[test]
    fn detects_powernukkitx_targets() {
        let gradle = r#"
            dependencies {
                compileOnly("org.powernukkitx:powernukkitx:1.20.0-r1")
            }
        "#;

        let (targets, confidence) = detect_targets_from_build_content(&gradle.to_lowercase());
        assert_eq!(targets.into_iter().collect::<Vec<_>>(), vec!["pnx"]);
        assert_eq!(confidence.as_str(), "high");
    }

    #[test]
    fn detects_legacy_cn_powernukkitx_builds_via_generic_indicator() {
        // cn.powernukkitx 已不是官方信号,但迁移前的旧构建仍应通过
        // 泛 powernukkitx 子串命中,避免存量插件漏检
        let gradle = r#"
            dependencies {
                compileOnly("cn.powernukkitx:powernukkitx:1.20.0-r1")
            }
        "#;

        let (targets, confidence) = detect_targets_from_build_content(&gradle.to_lowercase());
        assert_eq!(targets.into_iter().collect::<Vec<_>>(), vec!["pnx"]);
        assert_eq!(confidence.as_str(), "high");
    }

    #[test]
    fn detects_nukkit_mot_targets_without_motci() {
        let gradle = r#"
            repositories {
                maven { url = uri("https://repo.nukkit-mot.com/releases") }
            }

            dependencies {
                compileOnly("com.memoriesoftime:nukkit-mot:1.0.0")
            }
        "#;

        let (targets, confidence) = detect_targets_from_build_content(&gradle.to_lowercase());
        assert_eq!(targets.into_iter().collect::<Vec<_>>(), vec!["nkmot"]);
        assert_eq!(confidence.as_str(), "high");
    }

    #[test]
    fn does_not_treat_motci_as_runtime_target_signal() {
        let gradle = r#"
            repositories {
                maven { url = uri("https://motci.cn/repository/maven-public/") }
            }
        "#;

        let (targets, confidence) = detect_targets_from_build_content(&gradle.to_lowercase());
        assert!(targets.is_empty());
        assert_eq!(confidence.as_str(), "low");
    }

    #[test]
    fn detects_lumi_targets() {
        let gradle = r#"
            repositories {
                maven { url = uri("https://repo.lumi.su/snapshots") }
            }

            dependencies {
                compileOnly("com.koshakmine:Lumi:1.5.0-SNAPSHOT")
            }
        "#;

        let (targets, confidence) = detect_targets_from_build_content(&gradle.to_lowercase());
        assert_eq!(targets.into_iter().collect::<Vec<_>>(), vec!["lumi"]);
        assert_eq!(confidence.as_str(), "high");
    }

    #[test]
    fn detects_lumi_targets_in_maven_pom() {
        let pom = r#"
            <dependency>
                <groupId>com.koshakmine</groupId>
                <artifactId>Lumi</artifactId>
                <version>1.5.0-SNAPSHOT</version>
            </dependency>
        "#;

        let (targets, confidence) = detect_targets_from_build_content(&pom.to_lowercase());
        assert_eq!(targets.into_iter().collect::<Vec<_>>(), vec!["lumi"]);
        assert_eq!(confidence.as_str(), "high");
    }

    #[test]
    fn detects_lumi_from_repo_lumi_su_repository_alone() {
        let gradle = r#"
            repositories {
                maven { url = uri("https://repo.lumi.su/releases") }
            }
        "#;

        let (targets, confidence) = detect_targets_from_build_content(&gradle.to_lowercase());
        assert_eq!(targets.into_iter().collect::<Vec<_>>(), vec!["lumi"]);
        assert_eq!(confidence.as_str(), "high");
    }

    #[test]
    fn does_not_treat_legacy_repo_luminiadev_com_as_decisive_lumi_signal() {
        let gradle = r#"
            repositories {
                maven { url = uri("https://repo.luminiadev.com/releases") }
            }
        "#;

        let (targets, confidence) = detect_targets_from_build_content(&gradle.to_lowercase());
        assert!(targets.is_empty());
        assert_eq!(confidence.as_str(), "low");
    }

    #[test]
    fn legacy_repo_luminiadev_com_extends_cn_nukkit_shared_targets_with_lumi() {
        let gradle = r#"
            repositories {
                maven { url = uri("https://repo.luminiadev.com/releases") }
            }

            dependencies {
                compileOnly("cn.nukkit:nukkit:1.0-SNAPSHOT")
            }
        "#;

        let (targets, confidence) = detect_targets_from_build_content(&gradle.to_lowercase());
        assert_eq!(
            targets.into_iter().collect::<Vec<_>>(),
            vec!["lumi", "nkmot", "nkx"]
        );
        assert_eq!(confidence.as_str(), "medium");
    }

    #[test]
    fn treats_cn_nukkit_as_shared_nkx_and_nkmot_support() {
        let gradle = r#"
            dependencies {
                compileOnly("cn.nukkit:nukkit:1.0-SNAPSHOT")
            }
        "#;

        let (targets, confidence) = detect_targets_from_build_content(&gradle.to_lowercase());
        assert_eq!(
            targets.into_iter().collect::<Vec<_>>(),
            vec!["nkmot", "nkx"]
        );
        assert_eq!(confidence.as_str(), "medium");
    }

    #[test]
    fn detects_supported_manifest_paths() {
        assert!(is_plugin_manifest_path("src/main/resources/plugin.yml"));
        assert!(is_plugin_manifest_path(
            "modules/foo/src/main/resources/powernukkitx.yml"
        ));
        assert!(is_plugin_manifest_path("src/main/resources/nukkit.yml"));
        assert!(!is_plugin_manifest_path(
            "src/main/resources/not-plugin.yaml"
        ));
    }

    #[test]
    fn detects_annotation_manifest_paths() {
        assert!(is_annotation_manifest_path(
            "src/main/java/io/github/foo/Bar.java"
        ));
        assert!(!is_annotation_manifest_path(
            "src/main/resources/plugin.yml"
        ));
    }

    #[test]
    fn groups_manifest_paths_by_module() {
        let groups = group_manifest_paths(&[
            "src/main/resources/plugin.yml".to_string(),
            "src/main/resources/powernukkitx.yml".to_string(),
            "modules/economy/src/main/resources/plugin.yml".to_string(),
        ]);

        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].len(), 2);
        assert_eq!(groups[1].len(), 1);
    }

    #[test]
    fn groups_annotation_manifest_into_same_module_as_yml() {
        assert_eq!(
            module_key_from_manifest_path("modules/foo/src/main/java/com/foo/Bar.java"),
            "modules/foo"
        );
        assert_eq!(
            module_key_from_manifest_path("modules/foo/src/main/resources/plugin.yml"),
            "modules/foo"
        );

        let groups = group_manifest_paths(&[
            "modules/foo/src/main/resources/plugin.yml".to_string(),
            "modules/foo/src/main/java/com/foo/Bar.java".to_string(),
            "modules/baz/src/main/java/com/baz/Baz.java".to_string(),
        ]);

        assert_eq!(groups.len(), 2);
        // BTreeMap 按 key 排序:modules/baz 在前,modules/foo 在后
        assert_eq!(groups[0].len(), 1);
        assert_eq!(groups[1].len(), 2);
    }

    #[test]
    fn prefers_yml_manifests_over_annotation_manifest() {
        let paths = vec![
            "src/main/java/com/foo/Foo.java".to_string(),
            "src/main/resources/plugin.yml".to_string(),
        ];
        assert_eq!(
            select_primary_manifest_path(&paths),
            Some("src/main/resources/plugin.yml")
        );

        let annotation_only = vec!["src/main/java/com/foo/Foo.java".to_string()];
        assert_eq!(
            select_primary_manifest_path(&annotation_only),
            Some("src/main/java/com/foo/Foo.java")
        );
    }

    #[test]
    fn orders_manifest_candidates_by_priority() {
        let group = vec![
            "src/main/java/com/foo/ZListener.java".to_string(),
            "src/main/resources/nukkit.yml".to_string(),
            "src/main/java/com/foo/AMain.java".to_string(),
            "src/main/resources/plugin.yml".to_string(),
        ];
        let candidates = ordered_manifest_candidates(&group);

        let paths: Vec<&str> = candidates.iter().map(|p| p.as_str()).collect();
        assert_eq!(
            paths,
            vec![
                "src/main/resources/plugin.yml",
                "src/main/resources/nukkit.yml",
                // 同优先级保持字母序:主类 AMain 在误报 ZListener 之前
                "src/main/java/com/foo/AMain.java",
                "src/main/java/com/foo/ZListener.java",
            ]
        );
    }

    #[test]
    fn manifest_implies_pnx_from_powernukkitx_yml_and_annotation() {
        let (targets, confidence) =
            manifest_implied_targets(&["src/main/resources/powernukkitx.yml".to_string()]);
        assert_eq!(targets.into_iter().collect::<Vec<_>>(), vec!["pnx"]);
        assert_eq!(confidence.as_str(), "high");

        let (targets, confidence) =
            manifest_implied_targets(&["src/main/java/com/foo/Foo.java".to_string()]);
        assert_eq!(targets.into_iter().collect::<Vec<_>>(), vec!["pnx"]);
        assert_eq!(confidence.as_str(), "high");
    }

    #[test]
    fn nukkit_yml_manifest_implies_shared_family_targets() {
        let (targets, confidence) =
            manifest_implied_targets(&["src/main/resources/nukkit.yml".to_string()]);
        assert_eq!(
            targets.into_iter().collect::<Vec<_>>(),
            vec!["nkmot", "nkx", "pnx"]
        );
        assert_eq!(confidence.as_str(), "medium");
    }

    #[test]
    fn detects_org_powernukkitx_targets() {
        let pom = r#"
            <dependency>
                <groupId>org.powernukkitx</groupId>
                <artifactId>server</artifactId>
            </dependency>
            <repository>
                <url>https://repo.powernukkitx.org/releases</url>
            </repository>
        "#;

        let (targets, confidence) = detect_targets_from_build_content(&pom.to_lowercase());
        assert_eq!(targets.into_iter().collect::<Vec<_>>(), vec!["pnx"]);
        assert_eq!(confidence.as_str(), "high");
    }

    #[test]
    fn plain_powernukkitx_topics_map_to_pnx() {
        let (targets, confidence) =
            detect_targets_from_topics(&["powernukkitx".to_string(), "pnx".to_string()]);
        assert_eq!(targets.into_iter().collect::<Vec<_>>(), vec!["pnx"]);
        assert_eq!(confidence.as_str(), "medium");
    }

    #[test]
    fn categories_use_nukkit_prefixed_topics() {
        let categories = categories_from_topics(&[
            "nukkit-economy".to_string(),
            "utility".to_string(),
            "nukkit-plugin".to_string(),
        ]);

        assert_eq!(categories, vec!["economy", "utility"]);
    }

    #[test]
    fn category_detection_keeps_topics_when_ai_returns_no_categories() {
        let categories = combine_categories(vec!["economy".to_string()], Vec::new());

        assert_eq!(categories, vec!["economy"]);
    }

    #[test]
    fn category_detection_appends_ai_categories_without_duplicates() {
        let categories = combine_categories(
            vec!["economy".to_string(), "utility".to_string()],
            vec!["utility".to_string(), "management".to_string()],
        );

        assert_eq!(categories, vec!["economy", "utility", "management"]);
    }

    #[test]
    fn disabled_category_classification_uses_topics_without_calling_ai() {
        let mut repo = repo_with_dates("2024-01-01T00:00:00Z", "2024-01-01T00:00:00Z");
        repo.topics = vec!["nukkit-economy".to_string()];

        let categories = detect_categories_with_classifier(
            &repo,
            &BuildOptions {
                updating: Some(&existing_plugin("game/src/main/resources/plugin.yml")),
                ..Default::default()
            },
            |_| panic!("AI classifier should not be called for update builds"),
        );

        assert_eq!(categories, vec!["economy"]);
    }

    #[test]
    fn uses_module_suffix_for_multi_module_plugin_ids() {
        assert_eq!(
            build_plugin_id("owner/repo", "src/main/resources/plugin.yml", false),
            "owner/repo"
        );
        assert_eq!(
            build_plugin_id(
                "owner/repo",
                "modules/economy/src/main/resources/plugin.yml",
                true,
            ),
            "owner/repo--modules-economy"
        );
    }

    #[test]
    fn project_updated_timestamp_uses_push_activity_over_repository_metadata_updates() {
        let repo = repo_with_dates("2026-05-01T00:00:00Z", "2021-02-03T04:05:06Z");

        assert_eq!(
            project_updated_timestamp(&repo, &[]),
            parse_timestamp("2021-02-03T04:05:06Z")
        );
    }

    #[test]
    fn project_updated_timestamp_includes_newer_release_activity() {
        let repo = repo_with_dates("2026-05-01T00:00:00Z", "2021-02-03T04:05:06Z");
        let releases = vec![release_published_at("2022-06-07T08:09:10Z")];

        assert_eq!(
            project_updated_timestamp(&repo, &releases),
            parse_timestamp("2022-06-07T08:09:10Z")
        );
    }

    #[test]
    fn project_updated_timestamp_falls_back_to_repository_update_when_activity_dates_are_missing() {
        let repo = repo_with_dates("2026-05-01T00:00:00Z", "");

        assert_eq!(
            project_updated_timestamp(&repo, &[]),
            parse_timestamp("2026-05-01T00:00:00Z")
        );
    }

    fn release_with_assets(tag: &str, assets: &[(&str, u64)]) -> Release {
        Release {
            id: 1,
            tag_name: tag.to_string(),
            name: None,
            body: None,
            prerelease: false,
            draft: false,
            created_at: "2024-01-01T00:00:00Z".to_string(),
            published_at: "2024-01-01T00:00:00Z".to_string(),
            assets: assets
                .iter()
                .enumerate()
                .map(|(index, (name, size))| ReleaseAsset {
                    id: index as u64,
                    name: (*name).to_string(),
                    size: *size,
                    download_count: 0,
                    browser_download_url: format!(
                        "https://github.com/owner/repo/releases/download/{}/{}",
                        tag, name
                    ),
                    content_type: "application/java-archive".to_string(),
                    digest: None,
                })
                .collect(),
        }
    }

    fn version_at(name: &str, published_at: u64) -> Version {
        Version {
            version: name.to_string(),
            name: name.to_string(),
            prerelease: false,
            changelog: String::new(),
            files: Vec::new(),
            downloads: 0,
            published_at,
        }
    }

    #[test]
    fn release_files_exclude_attachments_and_foreign_platform_jars() {
        let release = release_with_assets(
            "v1.0.0",
            &[
                ("Thing-1.0.0.jar", 10),
                ("Thing-1.0.0-sources.jar", 5),
                ("Thing-Bukkit-1.0.0.jar", 20),
                ("Thing-Nukkit-1.0.0.jar", 30),
            ],
        );

        let files = release_version_files(
            &release,
            &JarContext {
                plugin_name: "Thing",
                repo_name: "thing-repo",
                manifest_path: "src/main/resources/plugin.yml",
                targets: &["nkx".to_string(), "nkmot".to_string()],
                is_multi_module: false,
            },
        );

        let names: Vec<&str> = files.iter().map(|file| file.filename.as_str()).collect();
        assert_eq!(names, vec!["Thing-Nukkit-1.0.0.jar", "Thing-1.0.0.jar"]);
        assert_eq!(files.iter().filter(|file| file.primary).count(), 1);
        assert!(files[0].primary);
        assert_eq!(files[0].filename, "Thing-Nukkit-1.0.0.jar");
    }

    #[test]
    fn release_files_put_module_jar_first_and_drop_other_platforms() {
        let release = release_with_assets(
            "v1.5.0",
            &[
                ("KraftLink-API-1.5.0.jar", 7),
                ("KraftLink-Bukkit-1.5.0.jar", 481),
                ("KraftLink-Nukkit-1.5.0.jar", 470),
                ("KraftLink.jar", 900),
            ],
        );

        let files = release_version_files(
            &release,
            &JarContext {
                plugin_name: "KraftLink",
                repo_name: "KraftLink",
                manifest_path: "nukkit/src/main/resources/nukkit.yml",
                targets: &["nkx".to_string(), "nkmot".to_string(), "pnx".to_string()],
                is_multi_module: true,
            },
        );

        let names: Vec<&str> = files.iter().map(|file| file.filename.as_str()).collect();
        assert_eq!(names, vec!["KraftLink-Nukkit-1.5.0.jar"]);
        assert!(files[0].primary);
    }

    #[test]
    fn release_files_drop_all_foreign_platform_jars() {
        let release = release_with_assets(
            "5.5.11",
            &[
                ("LuckPerms-Fabric-5.5.11.jar", 100),
                ("LuckPerms-NeoForge-5.5.11.jar", 100),
            ],
        );

        let files = release_version_files(
            &release,
            &JarContext {
                plugin_name: "LuckPerms",
                repo_name: "LuckPerms",
                manifest_path: "nukkit/loader/src/main/resources/plugin.yml",
                targets: &["nkx".to_string(), "nkmot".to_string()],
                is_multi_module: true,
            },
        );

        assert!(files.is_empty());
    }

    #[test]
    fn repository_prefixed_module_jar_is_not_an_attachment() {
        for module in ["FrostPlugin", "FrostApi"] {
            let filename = format!("{module}-1.jar");
            let release = release_with_assets("1", &[(&filename, 10)]);
            let files = release_version_files(
                &release,
                &JarContext {
                    plugin_name: "FrostNukkit",
                    repo_name: "Frost",
                    manifest_path: &format!("{module}/src/main/resources/plugin.yml"),
                    targets: &["nkx".into()],
                    is_multi_module: true,
                },
            );
            assert_eq!(files.len(), 1, "{module}");
            assert_eq!(files[0].filename, filename);
            assert!(files[0].primary);
        }
    }

    #[test]
    fn siblings_with_a_common_prefix_are_not_release_attachments() {
        for main in ["Foo-Nukkit-1.jar", "FooNukkit-1.jar"] {
            let release = release_with_assets("1", &[("FooEconomy-1.jar", 20), (main, 10)]);
            let files = release_version_files(
                &release,
                &JarContext {
                    plugin_name: "FooNukkit",
                    repo_name: "Foo",
                    manifest_path: "nukkit/src/main/resources/plugin.yml",
                    targets: &["nkx".into()],
                    is_multi_module: true,
                },
            );
            assert_eq!(files.len(), 1);
            assert_eq!(files[0].filename, main);
            assert!(files[0].primary);
        }
    }

    #[test]
    fn camel_case_platform_suffix_is_recognised() {
        let release = release_with_assets(
            "1.2.5",
            &[
                ("ShitBotApi-1.2.5.jar", 10),
                ("ShitBotBungee-1.2.5.jar", 20),
                ("ShitBotNukkit-1.2.5.jar", 30),
                ("ShitBotRenderer-1.2.5.jar", 40),
                ("ShitBotSpigot-1.2.5.jar", 50),
                ("ShitBotVelocity-1.2.5.jar", 60),
            ],
        );

        let files = release_version_files(
            &release,
            &JarContext {
                plugin_name: "ShitBotNukkit",
                repo_name: "ShitBot",
                manifest_path: "modules/platforms/nukkit/src/main/resources/plugin.yml",
                targets: &["nkmot".to_string()],
                is_multi_module: true,
            },
        );

        let names: Vec<&str> = files.iter().map(|file| file.filename.as_str()).collect();
        // CamelCase 平台词被剔除;拼接式产物名匹配不到模块目录标识,
        // 因此 API/Renderer 仍保留,但 primary 必须是 Nukkit 本体。
        assert_eq!(
            names,
            vec![
                "ShitBotNukkit-1.2.5.jar",
                "ShitBotApi-1.2.5.jar",
                "ShitBotRenderer-1.2.5.jar"
            ]
        );
        assert!(files[0].primary);
    }

    #[test]
    fn primary_prefers_primary_target_over_other_targets() {
        let release = release_with_assets(
            "1.4.3",
            &[
                ("Whitelister-1.4.3-Nukkit.jar", 76401),
                ("Whitelister-1.4.3-PNX.jar", 76403),
            ],
        );

        let files = release_version_files(
            &release,
            &JarContext {
                plugin_name: "Whitelister",
                repo_name: "Whitelister",
                manifest_path: "src/main/resources/plugin.yml",
                targets: &["nkx".to_string(), "nkmot".to_string(), "pnx".to_string()],
                is_multi_module: false,
            },
        );

        assert_eq!(files.len(), 2);
        assert_eq!(files[0].filename, "Whitelister-1.4.3-Nukkit.jar");
        assert!(files[0].primary);
    }

    #[test]
    fn mot_release_prefers_plain_rsnpc_jar_in_both_asset_orders() {
        let mot = ("RsNPC-2.5.2.jar", 10);
        let nkx = ("RsNPC-2.5.2-NKX.jar", 20);

        for assets in [[nkx, mot], [mot, nkx]] {
            let files = release_version_files(
                &release_with_assets("v2.5.2", &assets),
                &JarContext {
                    plugin_name: "RsNPC",
                    repo_name: "RsNPC",
                    manifest_path: "src/main/resources/plugin.yml",
                    targets: &["nkmot".to_string()],
                    is_multi_module: false,
                },
            );

            assert_eq!(files.len(), 2);
            assert_eq!(files[0].filename, mot.0);
            assert!(files[0].primary);
            assert_eq!(files[1].filename, nkx.0);
            assert!(!files[1].primary);
        }
    }

    #[test]
    fn release_prefers_jar_explicitly_matching_its_primary_target() {
        let release = release_with_assets(
            "v2.5.2",
            &[
                ("RsNPC-2.5.2.jar", 10),
                ("RsNPC-2.5.2-NKX.jar", 20),
                ("RsNPC-2.5.2-Nukkit-MOT.jar", 30),
            ],
        );

        for (target, primary) in [
            ("nkmot", "RsNPC-2.5.2-Nukkit-MOT.jar"),
            ("nkx", "RsNPC-2.5.2-NKX.jar"),
        ] {
            let files = release_version_files(
                &release,
                &JarContext {
                    plugin_name: "RsNPC",
                    repo_name: "RsNPC",
                    manifest_path: "src/main/resources/plugin.yml",
                    targets: &[target.to_string()],
                    is_multi_module: false,
                },
            );

            assert_eq!(files.len(), 3);
            assert_eq!(files[0].filename, primary);
            assert_eq!(files.iter().filter(|file| file.primary).count(), 1);
        }
    }

    #[test]
    fn mot_release_keeps_asset_order_without_exact_plain_sibling() {
        let nkx = ("RsNPC-2.5.2-NKX.jar", 20);
        for assets in [vec![nkx], vec![nkx, ("RsNPC-2.5.1.jar", 10)]] {
            let files = release_version_files(
                &release_with_assets("v2.5.2", &assets),
                &JarContext {
                    plugin_name: "RsNPC",
                    repo_name: "RsNPC",
                    manifest_path: "src/main/resources/plugin.yml",
                    targets: &["nkmot".to_string()],
                    is_multi_module: false,
                },
            );

            assert_eq!(files.len(), assets.len());
            assert_eq!(files[0].filename, nkx.0);
            assert!(files[0].primary);
        }
    }

    #[test]
    fn primary_keeps_asset_order_when_no_name_matches() {
        let release = release_with_assets(
            "1.0.0",
            &[("small-first.jar", 10), ("large-second.jar", 900)],
        );

        let files = release_version_files(
            &release,
            &JarContext {
                plugin_name: "Unrelated",
                repo_name: "unrelated-repo",
                manifest_path: "src/main/resources/plugin.yml",
                targets: &["nkx".to_string()],
                is_multi_module: false,
            },
        );

        assert_eq!(files.len(), 2);
        assert_eq!(files[0].filename, "small-first.jar");
        assert!(files[0].primary);
    }

    #[test]
    fn primary_prefers_exact_plugin_name_over_prefixed_library() {
        let release = release_with_assets(
            "v1.3.3",
            &[
                ("KraftLink-API-1.3.3.jar", 7),
                ("KraftLink-Bukkit-1.3.3.jar", 481),
                ("KraftLink.jar", 900),
            ],
        );

        let files = release_version_files(
            &release,
            &JarContext {
                plugin_name: "KraftLink",
                repo_name: "KraftLink",
                manifest_path: "nukkit/src/main/resources/nukkit.yml",
                targets: &["nkx".to_string()],
                is_multi_module: true,
            },
        );

        let names: Vec<&str> = files.iter().map(|file| file.filename.as_str()).collect();
        assert_eq!(names, vec!["KraftLink.jar", "KraftLink-API-1.3.3.jar"]);
        assert!(files[0].primary);
    }

    #[test]
    fn release_with_only_engine_jars_after_platform_filter_has_no_files() {
        let release = release_with_assets(
            "v1.18.1",
            &[
                ("HuHoBot-Engine-GraalJs-1.18.1.jar", 10),
                ("HuHoBot-Engine-GraalPy-1.18.1.jar", 20),
                ("HuHoBot-Penguin_Spigot-1.18.1.jar", 30),
            ],
        );

        let files = release_version_files(
            &release,
            &JarContext {
                plugin_name: "HuHoBotPenguin",
                repo_name: "PenguinAgent",
                manifest_path: "server/Nukkit/src/main/resources/plugin.yml",
                targets: &["nkx".to_string(), "nkmot".to_string()],
                is_multi_module: true,
            },
        );

        assert!(files.is_empty());
    }

    #[test]
    fn plugin_named_engine_is_not_dropped_as_auxiliary() {
        let release = release_with_assets(
            "v1.0",
            &[("Engine-1.0.jar", 10), ("Engine-Bukkit-1.0.jar", 20)],
        );

        let files = release_version_files(
            &release,
            &JarContext {
                plugin_name: "Engine",
                repo_name: "Engine",
                manifest_path: "src/main/resources/plugin.yml",
                targets: &["nkx".to_string()],
                is_multi_module: false,
            },
        );

        assert_eq!(files.len(), 1);
        assert_eq!(files[0].filename, "Engine-1.0.jar");
    }

    #[test]
    fn plugin_name_with_platform_word_is_not_treated_as_foreign() {
        let release = release_with_assets("v1.0", &[("PaperBridge-1.0.jar", 10)]);

        let files = release_version_files(
            &release,
            &JarContext {
                plugin_name: "PaperBridge",
                repo_name: "paperbridge",
                manifest_path: "src/main/resources/plugin.yml",
                targets: &["nkx".to_string()],
                is_multi_module: false,
            },
        );

        assert_eq!(files.len(), 1);
        assert!(files[0].primary);
    }

    #[test]
    fn single_module_release_with_only_foreign_jars_has_no_files() {
        let release = release_with_assets("v1.0", &[("Thing-Bukkit-1.0.jar", 10)]);

        let files = release_version_files(
            &release,
            &JarContext {
                plugin_name: "Thing",
                repo_name: "thing",
                manifest_path: "src/main/resources/plugin.yml",
                targets: &["nkx".to_string()],
                is_multi_module: false,
            },
        );

        assert!(files.is_empty());
    }

    #[test]
    fn multi_module_keeps_jars_whose_platform_word_belongs_to_the_name() {
        let release = release_with_assets(
            "v1.0",
            &[("PaperChat-1.0.jar", 10), ("PaperChat-Bukkit-1.0.jar", 20)],
        );

        let files = release_version_files(
            &release,
            &JarContext {
                plugin_name: "PaperChat",
                repo_name: "PaperChat",
                manifest_path: "nukkit/src/main/resources/plugin.yml",
                targets: &["nkx".to_string()],
                is_multi_module: true,
            },
        );

        assert_eq!(files.len(), 1);
        assert_eq!(files[0].filename, "PaperChat-1.0.jar");
        assert!(files[0].primary);
    }

    #[test]
    fn versions_are_sorted_newest_first() {
        let mut versions = vec![
            version_at("old", 100),
            version_at("new", 300),
            version_at("mid", 200),
        ];

        sort_versions_newest_first(&mut versions);

        let names: Vec<&str> = versions
            .iter()
            .map(|version| version.version.as_str())
            .collect();
        assert_eq!(names, vec!["new", "mid", "old"]);
    }

    #[test]
    fn finds_build_file_with_different_case() {
        let tree = vec![GitTreeEntry {
            path: "tutorialplugin/build.gradle".to_string(),
            entry_type: "blob".to_string(),
            sha: String::new(),
            size: None,
        }];

        let paths = find_build_file_paths(&tree, "TutorialPlugin/src/main/resources/plugin.yml");

        assert_eq!(paths, vec!["tutorialplugin/build.gradle"]);
    }

    #[test]
    fn rejects_non_manifest_filenames() {
        assert!(!is_plugin_manifest_path("src/main/resources/myplugin.yml"));
        assert!(!is_plugin_manifest_path(
            "src/main/resources/not-plugin.yaml"
        ));
    }

    #[test]
    fn ngifts_modules_resolve_only_their_own_runtime_and_primary_jar() {
        let catalog = r#"
            [libraries]
            mot = "com.nukkit-mot:nukkit-mot:1.26.70-R1"
            lumi = "com.koshakmine:Lumi:1.6.10-SNAPSHOT"
        "#;
        let root_build = "configure(listOf(project(\":plugin-lumi\"), project(\":plugin-mot\")))";
        let topics = vec!["nukkit-plugin".to_string()];

        let mot_targets = resolve_module_targets(TargetInputs {
            topics: &topics,
            is_submodule: true,
            manifest_paths: &["plugin-mot/src/main/resources/plugin.yml".to_string()],
            module_builds: &["compileOnly(libs.mot)".to_string()],
            root_builds: &[root_build.to_string()],
            catalog_toml: Some(catalog),
        })
        .expect("mot targets");
        assert_eq!(mot_targets.targets, vec!["nkmot"]);

        let lumi_targets = resolve_module_targets(TargetInputs {
            topics: &topics,
            is_submodule: true,
            manifest_paths: &["plugin-lumi/src/main/resources/plugin.yml".to_string()],
            module_builds: &["compileOnly(libs.lumi)".to_string()],
            root_builds: &[root_build.to_string()],
            catalog_toml: Some(catalog),
        })
        .expect("lumi targets");
        assert_eq!(lumi_targets.targets, vec!["lumi"]);

        let release = release_with_assets(
            "1.3.0",
            &[
                ("NGifts-1.3.0-Lumi.jar", 78647),
                ("NGifts-1.3.0-NukkitMOT.jar", 75179),
            ],
        );
        let mot_files = release_version_files(
            &release,
            &JarContext {
                plugin_name: "NGifts",
                repo_name: "NGifts",
                manifest_path: "plugin-mot/src/main/resources/plugin.yml",
                targets: &mot_targets.targets,
                is_multi_module: true,
            },
        );
        assert_eq!(mot_files[0].filename, "NGifts-1.3.0-NukkitMOT.jar");
        assert!(mot_files[0].primary);
        assert_eq!(mot_files.iter().filter(|f| f.primary).count(), 1);

        let lumi_files = release_version_files(
            &release,
            &JarContext {
                plugin_name: "NGifts",
                repo_name: "NGifts",
                manifest_path: "plugin-lumi/src/main/resources/plugin.yml",
                targets: &lumi_targets.targets,
                is_multi_module: true,
            },
        );
        assert_eq!(lumi_files[0].filename, "NGifts-1.3.0-Lumi.jar");
        assert!(lumi_files[0].primary);
    }

    #[test]
    fn foreign_only_submodules_are_not_claimed_via_repo_topics() {
        let topics = vec!["nukkit-plugin".to_string(), "bukkit-plugin".to_string()];
        let bukkit = resolve_module_targets(TargetInputs {
            topics: &topics,
            is_submodule: true,
            manifest_paths: &["bukkit/src/main/resources/plugin.yml".to_string()],
            module_builds: &[
                "<groupId>org.spigotmc</groupId><artifactId>spigot-api</artifactId>".to_string(),
            ],
            root_builds: &[
                "<modules><module>nukkit</module><module>bukkit</module></modules>".to_string(),
            ],
            catalog_toml: None,
        });
        assert!(bukkit.is_err());

        // 模块目录名是 bukkit 也不能豁免 Bukkit JAR 的平台过滤
        let bukkit_files = release_version_files(
            &release_with_assets("1.0.5", &[("discordrelay-bukkit-1.0.5.jar", 10)]),
            &JarContext {
                plugin_name: "DiscordRelay",
                repo_name: "DiscordRelay",
                manifest_path: "bukkit/src/main/resources/plugin.yml",
                targets: &["nkx".to_string(), "nkmot".to_string()],
                is_multi_module: true,
            },
        );
        assert!(bukkit_files.is_empty());

        let waterdog = resolve_module_targets(TargetInputs {
            topics: &["nukkit-plugin".to_string(), "waterdogpe-plugin".to_string()],
            is_submodule: true,
            manifest_paths: &["yrdatabase-waterdog/src/main/resources/plugin.yml".to_string()],
            module_builds: &["compileOnly 'dev.waterdog.waterdogpe:waterdog:2.0.3'".to_string()],
            root_builds: &[
                "def shadedModules = ['yrdatabase-nukkit', 'yrdatabase-waterdog']".to_string(),
            ],
            catalog_toml: None,
        });
        assert_eq!(waterdog.unwrap_err(), MissingTarget::ForeignRuntime);

        // 同仓库真正的 Nukkit 子模块不受仓库混合 topic 影响
        let nukkit = resolve_module_targets(TargetInputs {
            topics: &topics,
            is_submodule: true,
            manifest_paths: &["nukkit/src/main/resources/plugin.yml".to_string()],
            module_builds: &["compileOnly 'cn.nukkit:nukkit:1.0-SNAPSHOT'".to_string()],
            root_builds: &[],
            catalog_toml: None,
        })
        .expect("nukkit module targets");
        assert_eq!(nukkit.targets, vec!["nkx", "nkmot"]);
    }

    #[test]
    fn non_root_module_falls_back_to_root_build_only_when_untyped() {
        let resolved = resolve_module_targets(TargetInputs {
            topics: &["nukkit-plugin".to_string()],
            is_submodule: true,
            manifest_paths: &["nukkit-module/src/main/resources/plugin.yml".to_string()],
            module_builds: &["compileOnly(project(\":core\"))".to_string()],
            root_builds: &[
                "subprojects { dependencies { compileOnly 'cn.nukkit:nukkit:MOT' } }".to_string(),
            ],
            catalog_toml: None,
        })
        .expect("root build fallback");
        assert_eq!(resolved.targets, vec!["nkx", "nkmot"]);
    }

    #[test]
    fn pnxrtp_does_not_claim_terra_or_powernukkitx_server_jars() {
        let release = release_with_assets(
            "PNX-Terra-ConfigPack",
            &[
                ("PNX-Terra-1.0.0.jar", 11_359_699),
                ("powernukkitx.jar", 93_876_523),
            ],
        );
        // 该仓库只有一个清单且在 PNXRTP/ 子目录,is_multi_module 为 false 也不能放行 Terra JAR
        let files = release_version_files(
            &release,
            &JarContext {
                plugin_name: "PNXRTP",
                repo_name: "PNXRTP",
                manifest_path: "PNXRTP/src/main/resources/plugin.yml",
                targets: &["pnx".to_string()],
                is_multi_module: false,
            },
        );
        assert!(files.is_empty());

        // 单模块插件也不应把服务端本体当插件包,或压过插件本体
        let single = release_version_files(
            &release_with_assets(
                "v1.0",
                &[("powernukkitx.jar", 93_876_523), ("Foo-1.0.jar", 20_000)],
            ),
            &JarContext {
                plugin_name: "Foo",
                repo_name: "Foo",
                manifest_path: "src/main/resources/plugin.yml",
                targets: &["pnx".to_string()],
                is_multi_module: false,
            },
        );
        assert_eq!(single.len(), 1);
        assert_eq!(single[0].filename, "Foo-1.0.jar");
    }

    #[test]
    fn example_module_does_not_claim_main_module_release_jar() {
        let release = release_with_assets("0.1.0", &[("CommandRoute-0.1.0.jar", 21_334)]);
        let example_files = release_version_files(
            &release,
            &JarContext {
                plugin_name: "ExamplePlugin",
                repo_name: "CommandRoute",
                manifest_path: "example/src/main/resources/plugin.yml",
                targets: &["nkmot".to_string(), "nkx".to_string()],
                is_multi_module: true,
            },
        );
        assert!(example_files.is_empty());

        // 同仓库的根模块仍能正常认领主产物
        let root_files = release_version_files(
            &release,
            &JarContext {
                plugin_name: "CommandRoute",
                repo_name: "CommandRoute",
                manifest_path: "src/main/resources/plugin.yml",
                targets: &["nkmot".to_string(), "nkx".to_string()],
                is_multi_module: true,
            },
        );
        assert_eq!(root_files.len(), 1);
        assert!(root_files[0].primary);
    }

    #[test]
    fn motci_waterdog_module_ignores_nukkit_jar_even_with_stale_targets() {
        let build = motci_build(
            "https://motci.cn/job/YRDatabase/",
            &[
                (
                    "yrdatabase-nukkit-2.0.0.jar",
                    "yrdatabase-nukkit/build/libs/yrdatabase-nukkit-2.0.0.jar",
                ),
                (
                    "yrdatabase-waterdog.jar",
                    "yrdatabase-waterdog/build/libs/yrdatabase-waterdog.jar",
                ),
            ],
        );
        // 故意传入旧数据中混入的 nkx/nkmot targets,验证 target 词不再污染模块认领
        let snapshot = compose_motci_snapshot(
            &build,
            &JarContext {
                plugin_name: "YRDatabase-Waterdog",
                repo_name: "YRDatabase",
                manifest_path: "yrdatabase-waterdog/src/main/resources/plugin.yml",
                targets: &["nkmot".to_string(), "nkx".to_string()],
                is_multi_module: true,
            },
        )
        .expect("waterdog ci snapshot");

        assert_eq!(snapshot.files.len(), 1);
        assert_eq!(snapshot.files[0].filename, "yrdatabase-waterdog.jar");
        assert!(snapshot.files[0].primary);
    }

    #[test]
    fn motci_primary_uses_module_and_target_score_over_artifact_order() {
        let build = motci_build(
            "https://motci.cn/job/NGifts/",
            &[
                (
                    "NGifts-1.3.0-Lumi.jar",
                    "a/build/libs/NGifts-1.3.0-Lumi.jar",
                ),
                (
                    "NGifts-1.3.0-NukkitMOT.jar",
                    "b/build/libs/NGifts-1.3.0-NukkitMOT.jar",
                ),
            ],
        );
        let snapshot = compose_motci_snapshot(
            &build,
            &JarContext {
                plugin_name: "NGifts",
                repo_name: "NGifts",
                manifest_path: "plugin-mot/src/main/resources/plugin.yml",
                targets: &["nkmot".to_string()],
                is_multi_module: true,
            },
        )
        .expect("ci snapshot");

        assert_eq!(snapshot.files[0].filename, "NGifts-1.3.0-NukkitMOT.jar");
        assert!(snapshot.files[0].primary);
        assert_eq!(snapshot.files.iter().filter(|f| f.primary).count(), 1);
    }

    #[test]
    fn module_fallback_resolves_root_build_catalog_aliases() {
        let catalog = r#"
            [libraries]
            mot = "com.nukkit-mot:nukkit-mot:1.26.70"
            lumi = "com.koshakmine:Lumi:1.6.10-SNAPSHOT"
        "#;
        let root_build = "subprojects { dependencies { compileOnly(libs.mot) } }";

        let targets = resolve_module_targets(TargetInputs {
            topics: &["nukkit-plugin".to_string()],
            is_submodule: true,
            manifest_paths: &["plugin-mot/src/main/resources/plugin.yml".to_string()],
            module_builds: &["compileOnly(project(\":api\"))".to_string()],
            root_builds: &[root_build.to_string()],
            catalog_toml: Some(catalog),
        })
        .expect("fallback should resolve catalog alias used by root build");

        assert_eq!(targets.targets, vec!["nkmot"]);
    }

    #[test]
    fn bukkit_only_modules_do_not_fall_back_to_root_nukkit_build() {
        let root_build =
            "project(\":nukkit\") { dependencies { compileOnly \"cn.nukkit:nukkit:1.0\" } }";
        let manifest = ["plugin-bukkit/src/main/resources/plugin.yml".to_string()];

        // 直接写 org.bukkit 坐标
        assert!(
            resolve_module_targets(TargetInputs {
                topics: &["nukkit-plugin".to_string()],
                is_submodule: true,
                manifest_paths: &manifest,
                module_builds: &["compileOnly 'org.bukkit:bukkit:1.20-R0.1'".to_string()],
                root_builds: &[root_build.to_string()],
                catalog_toml: None
            })
            .is_err()
        );

        // 通过 catalog 别名引用 Bukkit 坐标
        let catalog = "[libraries]\nbukkit = \"org.bukkit:bukkit:1.20-R0.1\"";
        assert!(
            resolve_module_targets(TargetInputs {
                topics: &["nukkit-plugin".to_string()],
                is_submodule: true,
                manifest_paths: &manifest,
                module_builds: &["compileOnly(libs.bukkit)".to_string()],
                root_builds: &[root_build.to_string()],
                catalog_toml: Some(catalog)
            })
            .is_err()
        );
    }

    #[test]
    fn server_runtime_jar_filter_handles_versions_and_own_names() {
        assert!(is_server_runtime_jar("nukkit-mot-1.26.70", "Foo", "Foo"));
        assert!(is_server_runtime_jar("PowerNukkitX-1.6.0", "Foo", "Foo"));
        assert!(is_server_runtime_jar("Lumi-1.6.10", "Foo", "Foo"));
        assert!(is_server_runtime_jar("nukkit_1.15.1", "Foo", "Foo"));

        // 插件/仓库自身同名时豁免
        assert!(!is_server_runtime_jar("nukkit-mot", "nukkit-mot", "Foo"));
        assert!(!is_server_runtime_jar(
            "nukkit-mot-1.26.70",
            "Foo",
            "nukkit-mot"
        ));

        // 字母后缀的插件名不误伤
        assert!(!is_server_runtime_jar("nukkit-helper-1.0", "Foo", "Foo"));
        assert!(!is_server_runtime_jar("lumi-plugin", "Foo", "Foo"));

        // 带版本号本体不应压过插件本体成为 primary
        let release = release_with_assets(
            "1.0",
            &[("Foo-1.0.jar", 1000), ("nukkit-mot-1.26.70.jar", 50000)],
        );
        let files = release_version_files(
            &release,
            &JarContext {
                plugin_name: "Foo",
                repo_name: "Foo",
                manifest_path: "src/main/resources/plugin.yml",
                targets: &["nkmot".to_string()],
                is_multi_module: false,
            },
        );
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].filename, "Foo-1.0.jar");
        assert!(files[0].primary);
    }

    #[test]
    fn powernukkit_jars_are_not_matched_as_nkx_target() {
        assert!(!jar_matches_target("Foo-PowerNukkitX-1.0", "nkx"));
        assert!(!jar_matches_target("Foo-PowerNukkit-1.0", "nkx"));
        assert!(jar_matches_target("Foo-PowerNukkitX-1.0", "pnx"));
        assert!(jar_matches_target("Foo-PowerNukkit-1.0", "pnx"));
        assert!(jar_matches_target("ShitBotNukkit-1.0", "nkx"));
    }

    #[test]
    fn catalog_accessor_method_suffixes_are_stripped_when_matching_aliases() {
        let catalog = r#"
            [libraries]
            mot = "com.nukkit-mot:nukkit-mot:1.26.70"
            bukkit = "org.bukkit:bukkit:1.20-R0.1"
        "#;

        let mot_targets = resolve_module_targets(TargetInputs {
            topics: &["nukkit-plugin".to_string()],
            is_submodule: true,
            manifest_paths: &["plugin-mot/src/main/resources/plugin.yml".to_string()],
            module_builds: &["compileOnly(libs.mot.get())".to_string()],
            root_builds: &["compileOnly \"cn.nukkit:nukkit:1.0\"".to_string()],
            catalog_toml: Some(catalog),
        })
        .expect("libs.mot.get() should resolve catalog alias");
        assert_eq!(mot_targets.targets, vec!["nkmot"]);

        assert!(
            resolve_module_targets(TargetInputs {
                topics: &["nukkit-plugin".to_string()],
                is_submodule: true,
                manifest_paths: &["plugin-bukkit/src/main/resources/plugin.yml".to_string()],
                module_builds: &["compileOnly(libs.bukkit.orNull)".to_string()],
                root_builds: &["compileOnly \"cn.nukkit:nukkit:1.0\"".to_string()],
                catalog_toml: Some(catalog)
            })
            .is_err()
        );
    }

    #[test]
    fn concatenated_plugin_and_platform_jar_passes_module_gate() {
        let release = release_with_assets("1.0", &[("MyPluginNukkit-1.0.jar", 1000)]);
        let manifest = "nukkit/src/main/resources/plugin.yml";
        let targets = ["nkmot".to_string()];

        let files = release_version_files(
            &release,
            &JarContext {
                plugin_name: "MyPlugin",
                repo_name: "MyPlugin",
                manifest_path: manifest,
                targets: &targets,
                is_multi_module: true,
            },
        );
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].filename, "MyPluginNukkit-1.0.jar");
        assert!(files[0].primary);

        let build = motci_build(
            "https://motci.cn/job/x",
            &[("MyPluginNukkit-1.0.jar", "a/")],
        );
        let snapshot = compose_motci_snapshot(
            &build,
            &JarContext {
                plugin_name: "MyPlugin",
                repo_name: "MyPlugin",
                manifest_path: manifest,
                targets: &targets,
                is_multi_module: true,
            },
        )
        .expect("ci snapshot matched by plugin name with platform suffix");
        assert_eq!(snapshot.files[0].filename, "MyPluginNukkit-1.0.jar");

        // 非平台词后缀的同前缀产物(FooBar)不应被 Foo 模块认领
        let sibling = release_with_assets("1.0", &[("FooBar-1.0.jar", 1000)]);
        assert!(
            release_version_files(
                &sibling,
                &JarContext {
                    plugin_name: "Foo",
                    repo_name: "Repo",
                    manifest_path: "plugin-foo/src/main/resources/plugin.yml",
                    targets: &["nkmot".to_string()],
                    is_multi_module: true
                }
            )
            .is_empty()
        );
    }

    #[test]
    fn short_module_directory_jar_passes_module_gate() {
        // 模块目录 `mot` 长度 <4,产物名以目录名开头而非插件名 NGifts
        let manifest = "mot/src/main/resources/plugin.yml";
        let targets = ["nkmot".to_string()];
        let release = release_with_assets("1.3.0", &[("mot-1.3.0.jar", 1000)]);

        let files = release_version_files(
            &release,
            &JarContext {
                plugin_name: "NGifts",
                repo_name: "NGifts",
                manifest_path: manifest,
                targets: &targets,
                is_multi_module: true,
            },
        );
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].filename, "mot-1.3.0.jar");
        assert!(files[0].primary);

        let build = motci_build("https://motci.cn/job/m", &[("mot-1.3.0.jar", "a/")]);
        let snapshot = compose_motci_snapshot(
            &build,
            &JarContext {
                plugin_name: "NGifts",
                repo_name: "NGifts",
                manifest_path: manifest,
                targets: &targets,
                is_multi_module: true,
            },
        )
        .expect("ci snapshot for short module directory jar");
        assert_eq!(snapshot.files[0].filename, "mot-1.3.0.jar");

        // 长度 >=4 的模块目录仍不放宽,避免 `api` 模块乱认 `Foo-api` 伴随包
        let api_release = release_with_assets("1.0", &[("api-1.0.jar", 1000)]);
        assert!(
            release_version_files(
                &api_release,
                &JarContext {
                    plugin_name: "Foo",
                    repo_name: "Repo",
                    manifest_path: "nukkit-api/src/main/resources/plugin.yml",
                    targets: &targets,
                    is_multi_module: true
                }
            )
            .is_empty()
        );
    }

    #[test]
    fn nukkit_yml_descriptor_does_not_override_foreign_only_module_deps() {
        let manifest = ["bukkit/src/main/resources/nukkit.yml".to_string()];
        let root_build = "subprojects { dependencies { compileOnly 'cn.nukkit:nukkit:1.0' } }";

        // 通用 nukkit.yml 不应让声明了 Bukkit 依赖且无 Nukkit 构建依赖的子模块变成 Nukkit 插件
        assert!(
            resolve_module_targets(TargetInputs {
                topics: &["nukkit-plugin".to_string()],
                is_submodule: true,
                manifest_paths: &manifest,
                module_builds: &["compileOnly 'org.bukkit:bukkit:1.20-R0.1'".to_string()],
                root_builds: &[root_build.to_string()],
                catalog_toml: None
            })
            .is_err()
        );

        // powernukkitx.yml 是 PNX 专属强信号,不被通用 Bukkit 依赖声明抹掉
        let pnx_manifest = ["bukkit/src/main/resources/powernukkitx.yml".to_string()];
        let pnx = resolve_module_targets(TargetInputs {
            topics: &[],
            is_submodule: true,
            manifest_paths: &pnx_manifest,
            module_builds: &["compileOnly 'org.bukkit:bukkit:1.20-R0.1'".to_string()],
            root_builds: &[],
            catalog_toml: None,
        })
        .expect("pnx manifest keeps pnx target");
        assert_eq!(pnx.targets, vec!["pnx"]);

        // 本地 jar 间接依赖导致模块自身检测不到 Nukkit 时,仍可回退根构建脚本
        let local_jar = resolve_module_targets(TargetInputs {
            topics: &[],
            is_submodule: true,
            manifest_paths: &["nukkit/src/main/resources/plugin.yml".to_string()],
            module_builds: &["compileOnly files('libs/custom-nukkit.jar')".to_string()],
            root_builds: &[root_build.to_string()],
            catalog_toml: None,
        })
        .expect("local jar dependency falls back to root build");
        assert_eq!(local_jar.targets, vec!["nkx", "nkmot"]);
    }

    #[test]
    fn catalog_bundles_quoted_and_camel_case_accessors_are_resolved() {
        let catalog = r#"
            [libraries]
            nukkit-mot = "com.nukkit-mot:nukkit-mot:1.26.70"
            lumi-api = { group = "com.koshakmine", name = "Lumi", version = "1.6.10" }
            bukkit = "org.bukkit:bukkit:1.20-R0.1"

            [bundles]
            mot-suite = ["nukkit-mot"]
            lumi = ["lumi-api"]
            bukkit-only = ["bukkit"]
        "#;
        let manifest = ["plugin-mot/src/main/resources/plugin.yml".to_string()];
        let topics = vec!["nukkit-plugin".to_string()];
        let root_build = "dependencies { compileOnly 'cn.nukkit:nukkit:1.0' }".to_string();

        for build_snippet in [
            "compileOnly(libs.nukkitMot)",        // 驼峰访问器对应 nukkit-mot 别名
            "compileOnly(libs.\"nukkit-mot\")",   // 双引号访问器
            "compileOnly(libs.'nukkit-mot')",     // 单引号访问器
            "compileOnly(libs.bundles.motSuite)", // bundles 驼峰访问器
            "compileOnly(libs.bundles.\"mot-suite\")", // bundles 引号访问器
            "// compileOnly 'org.bukkit:bukkit:1.20'\ncompileOnly(libs.mot)", // 注释中的依赖不计
        ] {
            // 被注释掉的 Bukkit 依赖不计入模块证据
            let build = if build_snippet.starts_with("//") {
                format!("{}\ncompileOnly(libs.nukkitMot)", build_snippet)
            } else {
                build_snippet.to_string()
            };
            let detected = resolve_module_targets(TargetInputs {
                topics: &topics,
                is_submodule: true,
                manifest_paths: &manifest,
                module_builds: &[build],
                root_builds: std::slice::from_ref(&root_build),
                catalog_toml: Some(catalog),
            })
            .unwrap_or_else(|_| panic!("should resolve targets for {build_snippet}"));
            assert_eq!(
                detected.targets,
                vec!["nkmot"],
                "unexpected targets for {build_snippet}"
            );
        }

        let lumi = resolve_module_targets(TargetInputs {
            topics: &topics,
            is_submodule: true,
            manifest_paths: &["plugin-lumi/src/main/resources/plugin.yml".to_string()],
            module_builds: &["compileOnly(libs.bundles.lumi)".to_string()],
            root_builds: &[],
            catalog_toml: Some(catalog),
        })
        .expect("bundle resolves lumi library");
        assert_eq!(lumi.targets, vec!["lumi"]);

        // 通过 bundle 引用纯 Bukkit 库时同样触发 foreign-only 排除
        assert!(
            resolve_module_targets(TargetInputs {
                topics: &topics,
                is_submodule: true,
                manifest_paths: &["plugin-bukkit/src/main/resources/plugin.yml".to_string()],
                module_builds: &["compileOnly(libs.bundles.bukkitOnly)".to_string()],
                root_builds: &[root_build],
                catalog_toml: Some(catalog)
            })
            .is_err()
        );
    }

    #[test]
    fn foreign_only_skip_requires_unambiguous_runtime_dependencies() {
        let manifest = ["test/src/main/resources/plugin.yml".to_string()];
        let resolve = |builds: &[String]| {
            resolve_module_targets(TargetInputs {
                topics: &[],
                is_submodule: true,
                manifest_paths: &manifest,
                module_builds: builds,
                root_builds: &[],
                catalog_toml: None,
            })
        };
        let bukkit = "compileOnly 'org.bukkit:bukkit:1.20-R0.1'".to_string();
        assert_eq!(
            resolve(std::slice::from_ref(&bukkit)).unwrap_err(),
            MissingTarget::ForeignRuntime
        );
        let pom = "<dependency><groupId>org.spigotmc</groupId>
                   <artifactId>spigot-api</artifactId><scope>provided</scope></dependency>";
        assert_eq!(
            resolve(&[pom.into()]).unwrap_err(),
            MissingTarget::ForeignRuntime
        );
        let mixed =
            resolve(&[bukkit.clone(), "compileOnly 'cn.nukkit:nukkit:1.0'".into()]).unwrap();
        assert_eq!(mixed.targets, ["nkx", "nkmot"]);

        for builds in [
            vec!["// compileOnly 'io.papermc:paper-api:1.20'".into()],
            vec![
                "compileOnly files('libs/nukkit.jar')\n// deps".into(),
                "val helper = \"paper-api\"".into(),
            ],
            vec!["compileOnly project(\":core\")\nval repo = \"io.papermc\"".into()],
            vec!["maven { url = 'https://repo.waterdog.dev/releases' }".into()],
            vec![bukkit, "compileOnly files('libs/custom.jar')".into()],
        ] {
            assert_eq!(
                resolve(&builds).unwrap_err(),
                MissingTarget::InsufficientEvidence
            );
        }
    }

    #[test]
    fn non_root_release_fallback_filters_other_target_variants() {
        let release = release_with_assets(
            "1.3.0",
            &[
                ("NGifts-1.3.0-Lumi.jar", 78647),
                ("NGifts-1.3.0-NukkitMOT.jar", 75179),
                ("NGifts-1.3.0.jar", 70000),
            ],
        );

        let mot_files = release_version_files(
            &release,
            &JarContext {
                plugin_name: "NGifts",
                repo_name: "NGifts",
                manifest_path: "plugin-mot/src/main/resources/plugin.yml",
                targets: &["nkmot".to_string()],
                is_multi_module: true,
            },
        );
        let mot_names: Vec<&str> = mot_files.iter().map(|f| f.filename.as_str()).collect();
        assert_eq!(
            mot_names,
            vec!["NGifts-1.3.0-NukkitMOT.jar", "NGifts-1.3.0.jar"]
        );
        assert!(mot_files[0].primary);

        let lumi_files = release_version_files(
            &release,
            &JarContext {
                plugin_name: "NGifts",
                repo_name: "NGifts",
                manifest_path: "plugin-lumi/src/main/resources/plugin.yml",
                targets: &["lumi".to_string()],
                is_multi_module: true,
            },
        );
        let lumi_names: Vec<&str> = lumi_files.iter().map(|f| f.filename.as_str()).collect();
        assert_eq!(
            lumi_names,
            vec!["NGifts-1.3.0-Lumi.jar", "NGifts-1.3.0.jar"]
        );
        assert!(lumi_files[0].primary);
    }

    #[test]
    fn motci_root_module_matches_concatenated_platform_suffix_jar() {
        let build = motci_build(
            "https://motci.cn/job/root",
            &[(
                "MyPluginNukkit-1.0.jar",
                "build/libs/MyPluginNukkit-1.0.jar",
            )],
        );
        let snapshot = compose_motci_snapshot(
            &build,
            &JarContext {
                plugin_name: "MyPlugin",
                repo_name: "MyPluginRepo",
                manifest_path: "src/main/resources/plugin.yml",
                targets: &["nkmot".to_string()],
                is_multi_module: true,
            },
        )
        .expect("root module CI snapshot with concatenated platform word");
        assert_eq!(snapshot.files.len(), 1);
        assert_eq!(snapshot.files[0].filename, "MyPluginNukkit-1.0.jar");
    }

    #[test]
    fn server_runtime_jar_filter_handles_nukkit_mot_underscore_names() {
        assert!(is_server_runtime_jar("nukkit_mot-1.26.70", "Foo", "Foo"));
        assert!(!is_server_runtime_jar(
            "nukkit_mot-1.26.70",
            "nukkit_mot",
            "Foo"
        ));

        let release = release_with_assets(
            "1.0",
            &[("nukkit_mot-1.26.70.jar", 50000), ("Foo-1.0.jar", 1000)],
        );
        let files = release_version_files(
            &release,
            &JarContext {
                plugin_name: "Foo",
                repo_name: "Foo",
                manifest_path: "src/main/resources/plugin.yml",
                targets: &["nkmot".to_string()],
                is_multi_module: false,
            },
        );
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].filename, "Foo-1.0.jar");
        assert!(files[0].primary);
    }

    fn repository_build<'a>(
        repo: &'a Repository,
        read_file: &'a dyn Fn(&str) -> Result<String, String>,
    ) -> super::RepositoryBuild<'a> {
        super::RepositoryBuild {
            repo,
            updating: None,
            context: super::PostProcessContext {
                owner: "owner",
                repo: "repo",
                branch: "main",
            },
            read_file,
            is_multi_module: true,
            tree: vec![],
            releases: vec![],
            readme: String::new(),
            license: Default::default(),
            contributors: vec![],
            icon_url: String::new(),
            gallery: vec![],
            categories: vec![],
        }
    }

    #[test]
    fn discovery_and_update_skip_unreadable_siblings_without_runtime_evidence() {
        let repo = repo_with_dates("", "");
        let reads = std::cell::RefCell::new(Vec::new());
        let read_file = |path: &str| {
            reads.borrow_mut().push(path.to_owned());
            match path {
                "game/src/main/resources/nukkit.yml" => {
                    Ok("name: Game\nversion: '1'\nmain: test.Game".into())
                }
                _ => Err("not found".into()),
            }
        };
        let mut data = repository_build(&repo, &read_file);
        let game = "game/src/main/resources/nukkit.yml";
        let old = existing_plugin("game/src/main/resources/plugin.yml");
        for updating in [None, Some(&old)] {
            data.updating = updating;
            let mut result = super::BuildResult::default();
            for path in [game, "other/src/main/resources/plugin.yml"] {
                super::build_module(&data, &[path.into()], &mut result).unwrap();
            }
            assert_eq!(result.plugins.len(), 1);
            assert_eq!(result.plugins[0].id, "owner/repo--game");
            assert_eq!(result.plugins[0].manifest_path, game);
            assert!(result.unresolved_manifests.is_empty());
            assert_eq!(reads.take(), [game]);
        }
    }

    #[test]
    fn update_reads_only_the_stored_modules_build_and_manifest() {
        let repo = repo_with_dates("", "");
        let old = existing_plugin("game/src/main/resources/plugin.yml");
        let reads = std::cell::RefCell::new(Vec::new());
        let read_file = |path: &str| {
            reads.borrow_mut().push(path.to_owned());
            match path {
                "game/build.gradle" => Ok("compileOnly 'cn.nukkit:nukkit:1'".into()),
                "game/src/main/resources/plugin.yml" => {
                    Ok("name: Game\nversion: '1'\nmain: test.Game".into())
                }
                _ => Err("not found".into()),
            }
        };
        let mut data = repository_build(&repo, &read_file);
        data.updating = Some(&old);
        data.tree = ["other/build.gradle", "game/build.gradle"]
            .into_iter()
            .map(|path| GitTreeEntry {
                path: path.into(),
                entry_type: "blob".into(),
                sha: String::new(),
                size: None,
            })
            .collect();
        let mut result = super::BuildResult::default();
        for path in ["other/src/main/resources/plugin.yml", &old.manifest_path] {
            super::build_module(&data, &[path.into()], &mut result).unwrap();
        }
        assert_eq!(result.plugins.len(), 1);
        assert_eq!(result.plugins[0].id, old.id);
        assert_eq!(result.plugins[0].targets, ["nkx", "nkmot"]);
        assert_eq!(
            reads.into_inner(),
            ["game/build.gradle", &old.manifest_path]
        );
    }

    #[test]
    fn only_valid_manifests_without_runtime_evidence_can_be_retained() {
        let repo = repo_with_dates("", "");
        let mut data = repository_build(&repo, &|path| match path {
            "src/main/java/example/Test.java" => {
                Ok("package example; public class Test extends PluginBase {}".into())
            }
            "broken/src/main/resources/plugin.yml" => Ok("name: missing-main".into()),
            "valid/src/main/resources/plugin.yml" => {
                Ok("name: Foo\nversion: '1'\nmain: example.Foo".into())
            }
            _ => Err("not found".into()),
        });
        let mut result = super::BuildResult::default();
        let records = [
            "src/main/java/example/Test.java",
            "broken/src/main/resources/plugin.yml",
            "valid/src/main/resources/plugin.yml",
        ]
        .map(existing_plugin);
        for old in &records {
            data.updating = Some(old);
            super::build_module(&data, std::slice::from_ref(&old.manifest_path), &mut result)
                .unwrap();
        }
        assert!(result.plugins.is_empty());
        assert_eq!(
            result.unresolved_manifests,
            ["valid/src/main/resources/plugin.yml"]
        );
        let missing = existing_plugin("src/main/resources/plugin.yml");
        data.updating = Some(&missing);
        assert!(
            super::build_module(
                &data,
                &["src/main/resources/plugin.yml".into()],
                &mut result
            )
            .is_err()
        );
    }

    #[test]
    fn maven_description_quotes_do_not_activate_commented_dependencies() {
        let pom = r#"<project>
            <description>Owner's tools</description>
            <!-- <dependency><groupId>org.spigotmc</groupId>
                 <artifactId>spigot-api</artifactId></dependency> -->
            </project>"#;
        let detected = resolve_module_targets(TargetInputs {
            topics: &[],
            is_submodule: true,
            manifest_paths: &["game/src/main/resources/plugin.yml".into()],
            module_builds: &[pom.into()],
            root_builds: &["<project><groupId>cn.nukkit</groupId></project>".into()],
            catalog_toml: None,
        })
        .unwrap();
        assert_eq!(detected.targets, ["nkx", "nkmot"]);
    }

    #[test]
    fn gradle_constraints_do_not_override_inherited_runtime() {
        let build = r#"dependencies {
            constraints {
                implementation("org.spigotmc:spigot-api:1.20") { because("align } versions") }
                compileOnly(libs.bukkit)
            }
            implementation(project(":shared"))
        }"#;
        let detected = resolve_module_targets(TargetInputs {
            topics: &[],
            is_submodule: true,
            manifest_paths: &["game/src/main/resources/plugin.yml".into()],
            module_builds: &[build.into()],
            root_builds: &[
                "subprojects { dependencies { compileOnly('cn.nukkit:nukkit:1') } }".into(),
            ],
            catalog_toml: Some("[libraries]\nbukkit = 'org.bukkit:bukkit:1'"),
        })
        .unwrap();
        assert_eq!(detected.targets, ["nkx", "nkmot"]);
    }

    #[test]
    fn exclusions_and_config_strings_allow_inherited_nukkit() {
        let parent = "subprojects { dependencies { compileOnly(\"cn.nukkit:nukkit:1.0\") } }";
        for script in [
            r#"configurations.all { exclude(group = "org.bukkit", module = "bukkit") }"#,
            r#"val example = "org.spigotmc:spigot-api:1.20""#,
            "def example = '''\ncompileOnly('org.bukkit:bukkit:1')\n'''",
            r#"val example = """
                dependencies { implementation("org.spigotmc:spigot-api:1") }
            """"#,
            r#"def example = "dependencies { compileOnly 'org.bukkit:bukkit:1' }""#,
            "compileOnly(group = \"org.bukkit\", name = bukkit)",
            "compileOnly group: 'org.bukkit', name: 'bukkit' + '-annotations'",
            "add('testImplementation', 'org.spigotmc:spigot-api:1')",
            "compileOnly group: 'org.bukkit', name: 'shared'\nimplementation group: 'local', name: 'bukkit'",
            r#"configurations.all { exclude(group = libs.bukkit.get().group) }"#,
            r#"implementation("org.example:shared:1") { exclude(group = "io.papermc") }"#,
            "<dependency><groupId>org.example</groupId><artifactId>shared</artifactId>
             <exclusions><exclusion><groupId>org.bukkit</groupId><artifactId>bukkit</artifactId>
             </exclusion></exclusions></dependency>",
        ] {
            let detected = resolve_module_targets(TargetInputs {
                topics: &[],
                is_submodule: true,
                manifest_paths: &["game/src/main/resources/plugin.yml".into()],
                module_builds: &[script.into()],
                root_builds: &[parent.into()],
                catalog_toml: Some("[libraries]\nbukkit = \"org.bukkit:bukkit:1.20\""),
            })
            .unwrap_or_else(|_| panic!("lost inherited targets for {script}"));
            assert_eq!(detected.targets, ["nkx", "nkmot"]);
        }
    }

    #[test]
    fn only_active_runtime_dependencies_count() {
        for comment in [
            "// compileOnly 'cn.nukkit:nukkit:1.0'\n",
            "/* compileOnly(\"org.powernukkitx:powernukkitx:1\") */",
            "<!-- <groupId>cn.nukkit</groupId> -->",
            "exclude(\"META-INF/*\") // cn.nukkit\n",
        ] {
            let script = format!("{comment}compileOnly 'org.spigotmc:spigot-api:1.20'");
            let detected = resolve_module_targets(TargetInputs {
                topics: &[],
                is_submodule: true,
                manifest_paths: &["bukkit/src/main/resources/plugin.yml".into()],
                module_builds: &[script],
                root_builds: &[],
                catalog_toml: None,
            });
            assert_eq!(
                detected.unwrap_err(),
                MissingTarget::ForeignRuntime,
                "{comment}"
            );
        }
    }

    #[test]
    fn comments_do_not_supply_root_or_inherited_targets() {
        for is_submodule in [false, true] {
            let result = resolve_module_targets(TargetInputs {
                topics: &[],
                is_submodule,
                manifest_paths: &["example/src/main/resources/plugin.yml".into()],
                module_builds: &[],
                root_builds: &["<!-- <groupId>cn.nukkit</groupId> -->".into()],
                catalog_toml: Some("# mot = 'com.nukkit-mot:nukkit-mot:1'"),
            });
            assert_eq!(result.unwrap_err(), MissingTarget::InsufficientEvidence);
        }
    }

    #[test]
    fn maven_runtime_fields_can_be_reordered_but_must_share_a_dependency() {
        let group = "<groupId>org.spigotmc</groupId>";
        let artifact = "<artifactId>spigot-api</artifactId>";
        let direct = format!("<dependency>{artifact}<scope>provided</scope>{group}</dependency>");
        let resolve = |body: &str| {
            resolve_module_targets(TargetInputs {
                topics: &[],
                is_submodule: true,
                manifest_paths: &["game/src/main/resources/plugin.yml".into()],
                module_builds: &[format!("<project>{body}</project>")],
                root_builds: &["<project><groupId>cn.nukkit</groupId></project>".into()],
                catalog_toml: None,
            })
        };
        let deps = format!("<dependencies>{direct}</dependencies>");
        assert_eq!(resolve(&deps).unwrap_err(), MissingTarget::ForeignRuntime);
        for body in [
            format!("<dependencyManagement>{deps}</dependencyManagement>"),
            format!("<build><plugins><plugin>{deps}</plugin></plugins></build>"),
            deps.replace("provided", "test"),
            format!("<dependencies><dependency>{group}<artifactId>shared</artifactId></dependency>
                 <dependency>{artifact}<groupId>custom</groupId></dependency></dependencies>"),
            format!("<dependencies><dependency><exclusions><exclusion>{group}{artifact}</exclusion>
                 </exclusions><groupId>custom</groupId><artifactId>shared</artifactId></dependency></dependencies>"),
        ] {
            assert_eq!(resolve(&body).unwrap().targets, ["nkx", "nkmot"], "{body}");
        }
    }

    #[test]
    fn gradle_map_and_add_dependencies_prevent_sibling_runtime_fallback() {
        for script in [
            "compileOnly group: 'org.spigotmc', name: 'spigot-api', version: '1.20'",
            r#"compileOnly("""org.spigotmc:spigot-api:1.20""")"#,
            "implementation group: 'other', name: 'shared'\n    compileOnly group: 'org.bukkit',\n name: 'bukkit'",
            r#"compileOnly(name = "spigot-api", group = "org.spigotmc", version = "1.20")"#,
            r#"add("compileOnly", "dev.waterdog.waterdogpe:waterdog:2.0.3")"#,
            "add('implementation', libs.bukkit)",
        ] {
            let result = resolve_module_targets(TargetInputs {
                topics: &[],
                is_submodule: true,
                manifest_paths: &["proxy/src/main/resources/plugin.yml".into()],
                module_builds: &[format!("dependencies {{ {script} }}")],
                root_builds: &[
                    "project(':game') { dependencies { compileOnly 'cn.nukkit:nukkit:1' } }".into(),
                ],
                catalog_toml: Some("[libraries]\nbukkit = 'org.bukkit:bukkit:1'"),
            });
            assert_eq!(
                result.unwrap_err(),
                MissingTarget::ForeignRuntime,
                "{script}"
            );
        }
    }

    #[test]
    fn waterdog_runtime_with_shared_project_is_still_foreign() {
        let scripts = [
            "compileOnly 'dev.waterdog.waterdogpe:waterdog:2.0.3'\nimplementation project(':yrdatabase-api')".into()
        ];
        let detected = resolve_module_targets(TargetInputs {
            topics: &["nukkit-plugin".into()],
            is_submodule: true,
            manifest_paths: &["yrdatabase-waterdog/src/main/resources/plugin.yml".into()],
            module_builds: &scripts,
            root_builds: &["compileOnly 'cn.nukkit:nukkit:1.0'".into()],
            catalog_toml: None,
        });
        assert_eq!(detected.unwrap_err(), MissingTarget::ForeignRuntime);
    }

    #[test]
    fn release_fallback_only_scores_the_owning_plugin() {
        let release = release_with_assets("v1", &[("Foo-1.jar", 10), ("Bar-NukkitMOT-1.jar", 20)]);
        let files = release_version_files(
            &release,
            &JarContext {
                plugin_name: "Foo",
                repo_name: "Suite",
                manifest_path: "plugin-foo/src/main/resources/plugin.yml",
                targets: &["nkmot".into()],
                is_multi_module: true,
            },
        );
        assert_eq!(files[0].filename, "Foo-1.jar");
        assert!(files[0].primary);
        assert_eq!(files.len(), 1);
    }

    #[test]
    fn filtered_variant_cannot_claim_an_unrelated_release() {
        let release = release_with_assets("v1", &[("Foo-Lumi-1.jar", 10), ("Bar-1.jar", 20)]);
        let files = release_version_files(
            &release,
            &JarContext {
                plugin_name: "Foo",
                repo_name: "Suite",
                manifest_path: "plugin-foo/src/main/resources/plugin.yml",
                targets: &["nkmot".into()],
                is_multi_module: true,
            },
        );
        assert!(files.is_empty());
    }

    #[test]
    fn motci_fallback_rejects_other_runtime_even_when_concatenated() {
        for filename in ["NGiftsLumi-1.3.0.jar", "NGifts-1.3.0-Lumi.jar"] {
            let build = motci_build(
                "https://motci.cn/job/NGifts/",
                &[(filename, "plugin-lumi/")],
            );
            let snapshot = compose_motci_snapshot(
                &build,
                &JarContext {
                    plugin_name: "NGifts",
                    repo_name: "NGifts",
                    manifest_path: "plugin-mot/src/main/resources/plugin.yml",
                    targets: &["nkmot".into()],
                    is_multi_module: true,
                },
            );
            assert!(snapshot.is_none(), "{filename}");
        }
    }

    #[test]
    fn release_and_motci_exclude_waterdog_artifacts() {
        let nukkit = "JOOQConnector-Nukkit-1.0.2.jar";
        let waterdog = "JOOQConnector-WaterdogPE-1.0.2.jar";
        let release = release_with_assets("1.0.2", &[(nukkit, 10), (waterdog, 20)]);
        let build = motci_build(
            "https://motci.cn/job/JOOQ/",
            &[(nukkit, "nk/"), (waterdog, "wd/")],
        );
        let context = JarContext {
            plugin_name: "JOOQConnector",
            repo_name: "JOOQConnector-Hikari",
            manifest_path: "plugin-nukkit/src/main/resources/plugin.yml",
            targets: &["nkx".into(), "nkmot".into()],
            is_multi_module: true,
        };
        let files = release_version_files(&release, &context);
        let snapshot = compose_motci_snapshot(&build, &context).unwrap();
        for jars in [files, snapshot.files] {
            assert_eq!(jars.len(), 1);
            assert_eq!(jars[0].filename, nukkit);
        }
    }

    #[test]
    fn nukkit_directory_prefers_its_own_mot_build_in_releases_and_ci() {
        let context = JarContext {
            plugin_name: "Game",
            repo_name: "Suite",
            manifest_path: "nukkit/src/main/resources/plugin.yml",
            targets: &["nkmot".into()],
            is_multi_module: true,
        };
        let mot = "Game-Nukkit-MOT-1.jar";
        let generic = "Game-Nukkit-1.jar";
        let other = "Bar-Nukkit-1.jar";
        let repo = "Suite-Nukkit-MOT-1.jar";
        let plain = "Game-1.jar";
        for (assets, expected) in [
            (vec![mot, generic], vec![mot, generic]),
            (vec![generic, mot], vec![mot, generic]),
            (vec![other, mot], vec![mot]),
            (vec![mot, other], vec![mot]),
            (vec![repo], vec![repo]),
            (vec![plain, mot], vec![mot, plain]),
            (vec![repo, mot], vec![mot]),
            (vec![repo, plain], vec![plain]),
            (vec![other, "Game-NK-MOT-1.jar"], vec!["Game-NK-MOT-1.jar"]),
            (vec!["Suite-Other-Nukkit-MOT-1.jar"], vec![]),
            (
                vec!["Suite-1.0-Nukkit-MOT.jar"],
                vec!["Suite-1.0-Nukkit-MOT.jar"],
            ),
            (vec!["Bar-Nukkit-MOT-1.jar"], vec![]),
        ] {
            let release =
                release_with_assets("1", &assets.iter().map(|&f| (f, 1)).collect::<Vec<_>>());
            let build = motci_build(
                "https://motci.cn/job/Suite/",
                &assets.iter().map(|&f| (f, f)).collect::<Vec<_>>(),
            );
            let files = release_version_files(&release, &context);
            let ci = compose_motci_snapshot(&build, &context)
                .map(|v| v.files)
                .unwrap_or_default();
            for jars in [files, ci] {
                let names: Vec<_> = jars.iter().map(|f| f.filename.as_str()).collect();
                assert_eq!(names, expected, "{assets:?}");
                assert!(jars.iter().enumerate().all(|(i, f)| f.primary == (i == 0)));
            }
        }
    }

    #[test]
    fn nk_mot_is_not_an_nkx_primary_candidate() {
        let mot = "ViaBedrockDetect-1.0.0-NK-MOT.jar";
        let nk = "ViaBedrockDetect-1.0.0-NK.jar";
        let release = release_with_assets("1.0.0", &[(mot, 10), (nk, 20)]);
        let files = release_version_files(
            &release,
            &JarContext {
                plugin_name: "ViaBedrockDetect",
                repo_name: "ViaBedrockDetect",
                manifest_path: "Nukkit/src/main/resources/plugin.yml",
                targets: &["nkx".into(), "nkmot".into()],
                is_multi_module: true,
            },
        );
        assert_eq!(files[0].filename, nk);
        assert!(files[0].primary);
        assert!(jar_matches_target(mot, "nkmot"));
        assert!(!jar_matches_target(mot, "nkx"));
    }

    #[test]
    fn explicit_mot_directory_prefers_nk_mot_over_shared_nkx_target() {
        let mot = "ViaBedrockDetect-1.0.0-NK-MOT.jar";
        let nk = "ViaBedrockDetect-1.0.0-NK.jar";
        let context = JarContext {
            plugin_name: "ViaBedrockDetect",
            repo_name: "ViaBedrockDetect",
            manifest_path: "Nukkit-MOT/src/main/resources/plugin.yml",
            targets: &["nkx".into(), "nkmot".into()],
            is_multi_module: true,
        };
        let release =
            release_with_assets("1.0.0", &[("Other-NK-MOT.jar", 30), (nk, 20), (mot, 10)]);
        let files = release_version_files(&release, &context);
        assert_eq!(files[0].filename, mot);
        assert_eq!(files.len(), 2);
        let ci = motci_build("https://motci.cn/job/via/", &[(nk, "nk/"), (mot, "mot/")]);
        let snapshot = compose_motci_snapshot(&ci, &context).unwrap();
        assert_eq!(snapshot.files[0].filename, mot);
    }

    #[test]
    fn nested_module_includes_intermediate_parent_build_files() {
        let paths: Vec<GitTreeEntry> = [
            "platforms/nukkit/build.gradle",
            "platforms/build.gradle",
            "build.gradle",
            "gradle/libs.versions.toml",
            "other/build.gradle",
        ]
        .into_iter()
        .map(|path| GitTreeEntry {
            path: path.to_string(),
            entry_type: "blob".to_string(),
            sha: String::new(),
            size: None,
        })
        .collect();

        let found = find_build_file_paths(&paths, "platforms/nukkit/src/main/resources/plugin.yml");
        assert!(found.contains(&"platforms/nukkit/build.gradle"));
        assert!(found.contains(&"platforms/build.gradle"));
        assert!(found.contains(&"build.gradle"));
        assert!(!found.contains(&"other/build.gradle"));
    }
}
