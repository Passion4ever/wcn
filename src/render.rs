// ratatui 渲染。逐项对照 Python wcn2.py 的 render()。
// 设计:表格全部手绘(ratatui 的 Table 无法加表头横线/对齐表头)。
//  - 系统条:rich ProgressBar 风格的重线 ━ + 端帽 ╸(line_bar)
//  - GPU 概览显存条:实心块 █/░(cell_bar)
//  - GPU 概览 / CPU 进程:SIMPLE_HEAVY = 表头 + 全宽 ━ 横线 + 数据行(无竖线)
//  - GPU 进程:SQUARE 全网格(竖线 │ + ┼ 交叉 + 卡间横线)
// 配色相对主题:不设 fg=终端默认;dim/reversed/语义色。
use crate::collect::{CpuProc, Snapshot};
use ratatui::layout::{Alignment, Constraint, Direction, Flex, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph};
use ratatui::Frame;

#[derive(Clone, Copy, PartialEq)]
pub enum Mode {
    Full,
    Cpu,
}

/// 进程筛选。User 用于 [u](只看某人,精确匹配用户名);
/// Text 用于 [/](子串匹配 用户名 或 命令,不分大小写)。
#[derive(Clone, PartialEq)]
pub enum Filter {
    User(String),
    Text(String),
}

impl Filter {
    fn hit(&self, user: &str, cmd: &str) -> bool {
        match self {
            Filter::User(u) => user == u,
            Filter::Text(q) => {
                let q = q.to_lowercase();
                user.to_lowercase().contains(&q) || cmd.to_lowercase().contains(&q)
            }
        }
    }
    /// 标题上的后缀,如 " · 仅 user01"
    fn tag(&self) -> String {
        match self {
            Filter::User(u) => format!(" · 仅 {}", u),
            Filter::Text(q) => format!(" · 匹配 \"{}\"", q),
        }
    }
}

fn keep(filter: Option<&Filter>, p: &CpuProc) -> bool {
    filter.is_none_or(|f| f.hit(&p.user, &p.cmd))
}

/// CPU 进程表的排序依据,[s] 循环切换。都是降序([r] 反序只在 CPU 单页)。
#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub enum SortKey {
    #[default]
    Cpu,
    Mem,
    Time,
}

impl SortKey {
    pub fn next(self) -> Self {
        match self {
            SortKey::Cpu => SortKey::Mem,
            SortKey::Mem => SortKey::Time,
            SortKey::Time => SortKey::Cpu,
        }
    }
    fn label(self) -> &'static str {
        match self {
            SortKey::Cpu => "CPU%",
            SortKey::Mem => "内存",
            SortKey::Time => "运行时长",
        }
    }
    /// 表头里对应的列名(在它后面标 ▼/▲)
    fn column(self) -> &'static str {
        match self {
            SortKey::Cpu => "CPU%",
            SortKey::Mem => "RES",
            SortKey::Time => "TIME",
        }
    }
}

/// CPU 单页的滚动位置。render 按实际能显示的行数把 top 收回合法范围,并回填 page,
/// 主循环据此处理 PgUp/PgDn —— 一页多少行只有 render 知道。
#[derive(Clone, Copy, Default)]
pub struct Scroll {
    pub top: usize,
    pub page: usize,
}

/// 筛选 + 排序后的 CPU 进程。采样端已按瞬时 CPU% 降序;其余用稳定排序,
/// 同值时保持 CPU% 的先后。
fn cpu_view<'a>(snap: &'a Snapshot, filter: Option<&Filter>, sort: SortKey) -> Vec<&'a CpuProc> {
    let mut v: Vec<&CpuProc> = snap.cpu_procs.iter().filter(|p| keep(filter, p)).collect();
    match sort {
        SortKey::Cpu => {}
        SortKey::Mem => v.sort_by(|a, b| b.rss.cmp(&a.rss)),
        SortKey::Time => v.sort_by(|a, b| b.age.cmp(&a.age)),
    }
    v
}

fn dim() -> Style {
    Style::default().add_modifier(Modifier::DIM)
}
fn hdr_style() -> Style {
    Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)
}

fn pct_style(v: f64) -> Style {
    if v <= 0.0 {
        dim()
    } else if v < 50.0 {
        Style::default().fg(Color::Green)
    } else if v < 85.0 {
        Style::default().fg(Color::Yellow)
    } else {
        Style::default().fg(Color::Red)
    }
}
fn temp_style(v: i64) -> Style {
    if v < 60 {
        Style::default().fg(Color::Green)
    } else if v < 80 {
        Style::default().fg(Color::Yellow)
    } else {
        Style::default().fg(Color::Red)
    }
}
/// 交换行的配色与尾标。与 CPU/内存 同一套 pct_style(0%暗 / 低绿 / 高黄 / 很高红),
/// 只有"正在换页"压过一切标红 —— 换页才是性能此刻正在被拖累的信号。
/// 旧规则是"占用 >0 就黄",那会长期误报:实测本机 16G 被占、换页 0.00 MB/s、
/// 内存压力 PSI 全 0,却一直亮着黄色警告。Linux 把长期不碰的页换出去本就正常。
fn swap_style(pct: f64, active: bool) -> (Style, &'static str) {
    if active {
        (Style::default().fg(Color::Red), " ⇅")
    } else {
        (pct_style(pct), "")
    }
}

/// 负载按「负载/核数」上色 —— 于是红色在任何机器上都等于"超过本机核数、在排队",
/// 不用心算除核数。绿<70%,黄 70~100%,红 ≥100%。
fn load_style(load: f64, ncpu: usize) -> Style {
    let r = load / ncpu.max(1) as f64;
    if r < 0.7 {
        Style::default().fg(Color::Green)
    } else if r < 1.0 {
        Style::default().fg(Color::Yellow)
    } else {
        Style::default().fg(Color::Red)
    }
}
fn pi(s: &str) -> f64 {
    s.trim().parse::<f64>().unwrap_or(-1.0)
}

fn panel(title: &str, color: Color) -> Block<'static> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(color))
        .title(Span::raw(format!(" {} ", title)))
}

/// 字符显示宽度(粗略东亚宽=2)。
fn disp_w(c: char) -> usize {
    let u = c as u32;
    if (0x1100..=0x115F).contains(&u)
        || (0x2E80..=0xA4CF).contains(&u)
        || (0xAC00..=0xD7A3).contains(&u)
        || (0xF900..=0xFAFF).contains(&u)
        || (0xFE30..=0xFE4F).contains(&u)
        || (0xFF00..=0xFF60).contains(&u)
        || (0xFFE0..=0xFFE6).contains(&u)
        || (0x20000..=0x3FFFD).contains(&u)
    {
        2
    } else {
        1
    }
}
fn str_w(s: &str) -> usize {
    s.chars().map(disp_w).sum()
}

/// 超显示宽截断,结尾 …。
fn truncate_w(s: &str, max: usize) -> String {
    if str_w(s) <= max {
        return s.to_string();
    }
    if max == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut w = 0;
    for ch in s.chars() {
        let cw = disp_w(ch);
        if w + cw > max - 1 {
            break;
        }
        out.push(ch);
        w += cw;
    }
    out.push('…');
    out
}

/// 按显示宽对齐补空格(超长则截断)。
fn pad(s: &str, w: usize, align: Alignment) -> String {
    let dw = str_w(s);
    if dw > w {
        return truncate_w(s, w);
    }
    let sp = w - dw;
    match align {
        Alignment::Right => format!("{}{}", " ".repeat(sp), s),
        Alignment::Center => {
            let l = sp / 2;
            format!("{}{}{}", " ".repeat(l), s, " ".repeat(sp - l))
        }
        _ => format!("{}{}", s, " ".repeat(sp)),
    }
}

/// 实心块条 █/░(GPU 显存列)。
/// 渐变块:一个字符格 4 档(░▒▓█),关键是这几个字符都**铺满整格**,
/// 不像八分块 ▌ 那样只填半格、右半格露出终端背景色(那会在填充与空档之间显出一道黑缝)。
const SHADES: [&str; 4] = ["", "▒", "▓", "█"];

fn cell_bar(pct: f64, width: usize) -> Vec<Span<'static>> {
    let pct = pct.clamp(0.0, 100.0);
    // 以 1/4 格为单位算总长,整格画 █,余数画对应的渐变块
    let units = ((pct / 100.0 * (width * 4) as f64).round() as usize).min(width * 4);
    let full = units / 4;
    let rem = units % 4;
    let mut out = vec![Span::styled("█".repeat(full), pct_style(pct))];
    if rem > 0 {
        out.push(Span::styled(SHADES[rem].to_string(), pct_style(pct)));
    }
    let used = full + usize::from(rem > 0);
    out.push(Span::styled("░".repeat(width.saturating_sub(used)), dim()));
    out
}

/// 重线条 ━ + 端帽 ╸(rich ProgressBar 风格,系统面板用)。
fn line_bar(pct: f64, width: usize, style: Option<Style>) -> Vec<Span<'static>> {
    if width == 0 {
        return vec![];
    }
    let pct = pct.clamp(0.0, 100.0);
    // 以半格为单位:╸ 只覆盖半格,原来 floor 之后固定拿它收尾,100% 时最后半格永远是空的
    // (条永远差一口)。改成满格画 ━、余半格才画 ╸,顺带分辨率翻倍。
    let halves = ((pct / 100.0) * (width * 2) as f64).round() as usize;
    let halves = halves.min(width * 2);
    let full = halves / 2;
    let half = halves % 2;
    let st = style.unwrap_or_else(|| pct_style(pct));
    let mut spans = Vec::new();
    if full > 0 {
        spans.push(Span::styled("━".repeat(full), st));
    }
    if half > 0 {
        spans.push(Span::styled("╸".to_string(), st));
    }
    let used = full + half;
    if width > used {
        spans.push(Span::styled("━".repeat(width - used), dim()));
    }
    spans
}

fn hrule(w: usize) -> Line<'static> {
    // 两端各内缩 1 格:横线原来顶到边框,粗 ━ 直接撞在细 │ 上(全屏唯一的笔画冲突),
    // 而表头和数据都从第 1 格起 —— 内缩后三者同版心。
    // dim:它只是分隔,不该是全屏最亮最长的元素(同面板里次要的卡间 ─ 本来就是 dim 的)
    Line::from(vec![
        Span::raw(" "),
        Span::styled("━".repeat(w.saturating_sub(2)), dim()),
    ])
}

fn me_style(user: &str, me: &str) -> Option<Style> {
    if user == me {
        Some(Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD))
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)]
pub fn render(f: &mut Frame, snap: &Snapshot, mode: Mode, rev: bool, sort: SortKey, scroll: &mut Scroll,
              me: &str, host: &str, now: &str, paused: bool,
              filter: Option<&Filter>, typing: Option<&str>) {
    let area = f.area();
    let w = area.width as usize;
    let h = area.height as usize;
    let ngpu = snap.gpus.len();

    // 最小尺寸兜底
    let min_h = 12 + ngpu;
    if w < 60 || h < min_h {
        let msg = vec![
            Line::from(format!("当前  {} × {}", w, h)),
            Line::from(format!("建议至少  60 × {}", min_h)),
            Line::from(""),
            Line::from(Span::styled("(调小字体可获得更多空间)", dim())),
        ];
        let bw = 36u16.min(area.width);
        let bh = 6u16.min(area.height);
        let rect = Rect {
            x: area.x + area.width.saturating_sub(bw) / 2,
            y: area.y + area.height.saturating_sub(bh) / 2,
            width: bw,
            height: bh,
        };
        f.render_widget(Paragraph::new(msg).alignment(Alignment::Center).block(panel("窗口太小", Color::Red)), rect);
        return;
    }

    if mode == Mode::Cpu {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(1), Constraint::Min(0), Constraint::Length(1)])
            .split(area);
        render_header(f, chunks[0], snap, host, now, paused);
        let n = h.saturating_sub(6).max(3);
        // 筛选在完整进程集合上做(采样端已不再截断),否则会静默漏掉大量进程
        let mut procs = cpu_view(snap, filter, sort);
        if rev {
            procs.reverse();
        }
        // 先收回合法范围再相加(End 键会把 top 设成 usize::MAX)
        scroll.top = scroll.top.min(procs.len().saturating_sub(n));
        scroll.page = n;
        let page = &procs[scroll.top..(scroll.top + n).min(procs.len())];
        let order = if rev { "升序" } else { "降序" };
        let tag = filter.map(|f| f.tag()).unwrap_or_default();
        let title = format!("CPU 进程{}", tag);
        // 一屏放得下就说"显示 N";放不下说清楚现在看的是第几条到第几条
        let range = if procs.len() > n {
            format!("第 {}-{}", scroll.top + 1, scroll.top + page.len())
        } else {
            format!("显示 {}", page.len())
        };
        let count = format!(" 共 {} · {} · 按 {} {} ", procs.len(), range, sort.label(), order);
        let inner_w = chunks[1].width.saturating_sub(2) as usize;
        let lines = cpu_lines(page, me, true, inner_w, sort, rev);
        let bc = if filter.is_some() { Color::Yellow } else { Color::Blue };
        f.render_widget(
            Paragraph::new(lines)
                .block(panel(&title, bc).title_top(Line::from(count).right_aligned())),
            chunks[1],
        );
        f.render_widget(Paragraph::new(hint_line(paused, typing, true, w)), chunks[2]);
        return;
    }

    // 完整视图高度预算
    let sys_rows = 3 + if snap.swap.1 > 0.0 { 1 } else { 0 };
    let sys_panel_h = sys_rows + 2;
    let gpu_overview_h = ngpu + 4; // header + ━ + 各卡 + 边框2
    let side_by_side = w >= 120;
    let top_h = if side_by_side {
        sys_panel_h.max(gpu_overview_h)
    } else {
        sys_panel_h + gpu_overview_h
    };

    let ncards = {
        let mut s = std::collections::BTreeSet::new();
        for p in &snap.gpu_procs {
            s.insert(p.gpu.clone());
        }
        s.len()
    };
    let cprocs = cpu_view(snap, filter, sort);
    let remaining = h.saturating_sub(2 + top_h);
    let cpu_chrome = 4; // 边框2 + 表头1 + 横线1

    // GPU 进程表必须按剩余高度收缩。不 clamp 的话总高会超出屏幕,布局求解器转而去挤
    // 上面那块,表现为 GPU 概览"整张卡凭空消失"而边框照常闭合 —— 肉眼看不出少了卡,
    // 而"哪张卡是空的"正是这工具要回答的问题。宁可少列几个进程,概览必须完整。
    let gp_need = snap.gpu_procs.len() + ncards.saturating_sub(1); // 进程行 + 卡间分隔线
    let gp_content = gp_need.min(remaining.saturating_sub(4));     // 4 = 边框2+表头1+横线1
    // 有 chrome 的空间就画面板(内容行可为 0):没进程时是空面板,挤不下时靠标题说明,
    // 都比留一块无解释的空白强。但整机没有 GPU 时("无 NVIDIA GPU"已在上面说明白了)
    // 这块空表纯属占地方,直接不画,把 4 行让给 CPU 进程。
    let gpu_procs_h = if ngpu == 0 || remaining < 4 { 0 } else { 4 + gp_content };
    // .max(1):筛出 0 条时也保留面板(否则整块凭空消失,像是坏了)
    // 不设上限:原来封顶 10 行,大终端下面板底部空出一大片,而进程明明还有上千个
    let want_cpu = cprocs.len().max(1);
    let cpu_rows = remaining.saturating_sub(gpu_procs_h + cpu_chrome).min(want_cpu);
    let cpu_panel_h = if cpu_rows >= 1 { cpu_rows + cpu_chrome } else { 0 };

    let mut cons = vec![
        Constraint::Length(1),
        Constraint::Length(top_h as u16),
        Constraint::Length(gpu_procs_h as u16), // 可能为 0(挤不下时整块不画)
    ];
    if cpu_panel_h > 0 {
        cons.push(Constraint::Length(cpu_panel_h as u16));
    }
    cons.push(Constraint::Min(0));
    cons.push(Constraint::Length(1));
    let chunks = Layout::default().direction(Direction::Vertical).constraints(cons).split(area);

    render_header(f, chunks[0], snap, host, now, paused);
    render_top(f, chunks[1], snap, side_by_side);
    if gpu_procs_h > 0 {
        render_gpu_procs(f, chunks[2], snap, me, gp_content);
    }
    if cpu_panel_h > 0 {
        let procs: Vec<&CpuProc> = cprocs.iter().take(cpu_rows).copied().collect();
        let inner_w = chunks[3].width.saturating_sub(2) as usize;
        let lines = cpu_lines(&procs, me, false, inner_w, sort, false);
        let tag = filter.map(|f| f.tag()).unwrap_or_default();
        let bc = if filter.is_some() { Color::Yellow } else { Color::Blue };
        // 不写死 "Top 10":实际行数由剩余高度决定,可能只有 1 行;筛选后更要给总数
        let title = format!("CPU 进程{}", tag);
        let count = format!(" 共 {} · 显示 {} · 按 {} ", cprocs.len(), cpu_rows, sort.label());
        f.render_widget(
            Paragraph::new(lines)
                .block(panel(&title, bc).title_top(Line::from(count).right_aligned())),
            chunks[3],
        );
    }
    let hint = chunks.last().unwrap();
    f.render_widget(Paragraph::new(hint_line(paused, typing, false, w)), *hint);
}

/// 底部提示行。输入搜索时整行让位给搜索框。
fn hint_line<'a>(paused: bool, typing: Option<&str>, cpu_page: bool, width: usize) -> Line<'a> {
    if let Some(buf) = typing {
        return Line::from(vec![
            Span::raw("  "),
            Span::styled("搜索: ", Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)),
            Span::styled(buf.to_string(), Style::default().fg(Color::Yellow)),
            Span::styled("▏", Style::default().fg(Color::Yellow)),
            Span::styled("   (用户名或命令   回车确认   Esc 取消)", dim()),
        ]);
    }
    let pk = if paused { "[p] 继续" } else { "[p] 暂停" };
    // (文字, 重要性):放不下时从重要性最低的开始省,[q] 退出永远留着。
    // 不能简单从尾部截断 —— 那样最先丢的正好是"退出"。
    let mut items: Vec<(&str, u8)> = if cpu_page {
        vec![("[c] 返回", 8), ("[s] 排序", 6), ("[r] 反序", 3), ("[↑↓ PgUp/Dn] 翻页", 5)]
    } else {
        vec![("[c] CPU页", 8), ("[s] 排序", 6)]
    };
    items.extend([("[u] 仅我", 4), ("[/] 搜索", 7), (pk, 2), ("[q] 退出", 9)]);
    let fits = |it: &[(&str, u8)]| 2 + it.iter().map(|(t, _)| str_w(t) + 2).sum::<usize>() <= width;
    while !fits(&items) && items.len() > 1 {
        let (i, _) = items.iter().enumerate().min_by_key(|(_, (_, p))| *p).unwrap();
        items.remove(i);
    }
    let text: Vec<&str> = items.iter().map(|(t, _)| *t).collect();
    Line::from(Span::styled(format!("  {}", text.join("  ")), dim()))
}

fn render_header(f: &mut Frame, area: Rect, snap: &Snapshot, host: &str, now: &str, paused: bool) {
    // 左右各缩 2 格:全屏文字基线都在第 2 列(面板边框 + 1 格),顶栏原来从第 0 列起、
    // 右端顶到最外沿,是唯一破版心的元素。
    let area = Rect {
        x: area.x + 2,
        width: area.width.saturating_sub(4),
        ..area
    };
    // 左:身份类信息(版本 / 主机 / 开机时长)
    let left = Line::from(vec![
        Span::styled(concat!("wcn v", env!("CARGO_PKG_VERSION")), hdr_style()),
        Span::styled(format!(" @ {}", host), dim()),
        Span::styled(
            format!(" · 开机 {}", crate::parse::fmt_uptime(snap.uptime as i64)),
            dim(),
        ),
    ]);
    let tail = if paused {
        Span::styled("⏸ 已暂停", Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD))
    } else {
        Span::styled("刷新 0.8s", dim())
    };
    // 右:动态信息(负载 1/5/15 分钟 / 时间 / 刷新)。窄了先裁掉最左的负载,时间/刷新恒可见。
    // 负载显示成「占本机核数的百分比」而不是原始值:原始值必须先知道这台机器几核才读得懂
    // (33.10 在 112 核上是闲、在 16 核上是严重超载),换台机器就得重新心算。
    // 百分比自解释,>100% 即排队。颜色同口径。
    let ncpu = snap.ncpu; // 数 /proc/stat 得到的全机核数,不受 taskset 亲和性影响
    let (l1, l5, l15) = snap.load;
    let mut spans = vec![Span::styled("负载 ", dim())];
    for (i, v) in [l1, l5, l15].iter().enumerate() {
        if i > 0 {
            spans.push(Span::styled(" ", dim()));
        }
        let pct = v / ncpu.max(1) as f64 * 100.0;
        spans.push(Span::styled(format!("{:.0}%", pct), load_style(*v, ncpu)));
    }
    spans.push(Span::styled(" · ", dim()));
    spans.push(Span::styled(format!("{} · ", now), dim()));
    spans.push(tail);
    // 按右半的实际宽度切,而不是各占一半 —— 各占一半时右半放不下就从尾部裁,
    // 结果被裁掉的正是"刷新/时间",与本函数注释里承诺的相反(实测 100 列丢 "刷新 0.8s")。
    // 现在窄了先挤左边的主机名,时间/刷新恒可见。
    let rw: usize = spans.iter().map(|s| str_w(&s.content)).sum();
    let right = Line::from(spans).alignment(Alignment::Right);
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        // +2:右半留一点余量,窄屏时左半被截也不会和右半贴在一起
        .constraints([Constraint::Min(0), Constraint::Length(rw as u16 + 2)])
        .split(area);
    f.render_widget(Paragraph::new(left), cols[0]);
    f.render_widget(Paragraph::new(right), cols[1]);
}

fn render_top(f: &mut Frame, area: Rect, snap: &Snapshot, side_by_side: bool) {
    if side_by_side {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Length(34), Constraint::Min(0)])
            .split(area);
        render_sys(f, cols[0], snap);
        render_gpu_overview(f, cols[1], snap);
    } else {
        let sys_rows = 3 + if snap.swap.1 > 0.0 { 1 } else { 0 };
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length((sys_rows + 2) as u16), Constraint::Min(0)])
            .split(area);
        render_sys(f, rows[0], snap);
        render_gpu_overview(f, rows[1], snap);
    }
}

enum Mid {
    /// 进度条。Some(style) 时用指定颜色画已填充段(交换行换页时整行统一为红),
    /// None 则按填充比例走 pct_style。
    Bar(f64, Option<Style>),
    Text(Vec<Span<'static>>),
}

fn render_sys(f: &mut Frame, area: Rect, snap: &Snapshot) {
    let block = panel("系统", Color::Cyan);
    let inner0 = block.inner(area);
    f.render_widget(block, area);
    // 左右各留 1 空格(对齐 Python panel padding)
    let inner = Rect {
        x: inner0.x + 1,
        y: inner0.y,
        width: inner0.width.saturating_sub(2),
        height: inner0.height,
    };
    let (mu, mt) = snap.mem;
    let mem_pct = if mt > 0.0 { mu / mt * 100.0 } else { 0.0 };
    let cpu = snap.cpu;
    let (sw_used, sw_total, sw_active) = snap.swap;
    let (down, up) = snap.net;

    let mut rows: Vec<(Span, Mid, Line)> = Vec::new();
    rows.push((
        Span::styled("CPU", Style::default().fg(Color::Cyan)),
        Mid::Bar(cpu, None),
        Line::from(Span::styled(format!("{:.0}%", cpu), pct_style(cpu))).alignment(Alignment::Right),
    ));
    rows.push((
        Span::styled("内存", Style::default().fg(Color::Magenta)),
        Mid::Bar(mem_pct, None),
        Line::from(Span::styled(format!("{:.0}/{:.0}G", mu, mt), pct_style(mem_pct))).alignment(Alignment::Right),
    ));
    if sw_total > 0.0 {
        let sw_pct = sw_used / sw_total * 100.0;
        let (col, tail) = swap_style(sw_pct, sw_active);
        rows.push((
            Span::styled("交换", col),
            Mid::Bar(sw_pct, Some(col)),
            Line::from(Span::styled(format!("{:.0}/{:.0}G{}", sw_used, sw_total, tail), col))
                .alignment(Alignment::Right),
        ));
    }
    rows.push((
        Span::styled("网络", Style::default().fg(Color::Blue)),
        Mid::Text(vec![
            Span::styled(format!("↓ {:.1}  ", down), Style::default().fg(Color::Green)),
            Span::styled(format!("↑ {:.1}", up), Style::default().fg(Color::Yellow)),
        ]),
        Line::from(Span::styled("MB/s", dim())).alignment(Alignment::Right),
    ));

    let row_areas = Layout::default()
        .direction(Direction::Vertical)
        .constraints(vec![Constraint::Length(1); rows.len()])
        .flex(Flex::Center)
        .split(inner);
    for (i, (label, mid, value)) in rows.into_iter().enumerate() {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Length(5), Constraint::Min(4), Constraint::Length(10)])
            .split(row_areas[i]);
        f.render_widget(Paragraph::new(Line::from(label)), cols[0]);
        match mid {
            Mid::Bar(r, st) => {
                let bar = line_bar(r, cols[1].width as usize, st);
                f.render_widget(Paragraph::new(Line::from(bar)), cols[1]);
            }
            Mid::Text(spans) => {
                f.render_widget(Paragraph::new(Line::from(spans)), cols[1]);
            }
        }
        f.render_widget(Paragraph::new(value), cols[2]);
    }
}

/// 显卡数据超过这么多秒没更新,就在 GPU 面板上标出来(正常每 0.8s 一份)。
const GPU_STALE_SECS: f64 = 3.0;

/// GPU 概览显存条的宽度范围(见 render_gpu_overview)。
const BAR_MIN: usize = 10;
const BAR_MAX: usize = 20;
/// 列距超过这个数时,才开始把多余宽度挪给显存条。
const GAP_MAX: usize = 4;

fn render_gpu_overview(f: &mut Frame, area: Rect, snap: &Snapshot) {
    let title = if snap.driver.is_empty() {
        "GPU".to_string()
    } else if snap.cuda.is_empty() {
        format!("GPU · 驱动 {}", snap.driver)
    } else {
        format!("GPU · 驱动 {} · CUDA {}", snap.driver, snap.cuda)
    };
    let mut block = panel(&title, Color::Green);
    // 显卡数据在单独线程里读,驱动卡住时这里的数字会停住 —— 必须写出来,
    // 否则停住的旧数字看上去和正常的一模一样
    if !snap.gpus.is_empty() && snap.gpu_age > GPU_STALE_SECS {
        block = block.title_top(
            Line::from(Span::styled(
                format!(" 显卡响应慢 · 数据停在 {:.0} 秒前 ", snap.gpu_age),
                Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
            ))
            .right_aligned(),
        );
    }
    let inner = block.inner(area);
    f.render_widget(block, area);
    let iw = inner.width as usize;
    if snap.gpus.is_empty() {
        let msg = if snap.gpu_wait {
            " 正在读取显卡…(驱动响应慢)"
        } else {
            " 无 NVIDIA GPU / 驱动库(NVML)不可用"
        };
        f.render_widget(Paragraph::new(msg), inner);
        return;
    }
    let show_membar = iw >= 80;
    let headers = ["卡号", "名称", "显存用量", "利用率", "温度", "功耗"];
    let aligns = [
        Alignment::Center,
        Alignment::Left,
        Alignment::Left,
        Alignment::Right,
        Alignment::Right,
        Alignment::Right,
    ];
    // 各 GPU 的文本(用于算列宽)
    // 四舍五入而非截断:截断会把 1892MiB 说成 "1G"(实为 1.85G),
    // 也会把 A6000 的 49140MiB 总量说成 "47G"(实为 48G)。
    let gb = |m: i64| (m as f64 / 1024.0).round() as i64;
    // 已用固定右对齐 3 位,数字才会上下对齐(现无 4 位数显存的卡);
    // 总量按各卡最大宽度补齐 —— 总量是静态的,不会像已用那样变动导致列宽抖动。
    let tw = snap.gpus.iter().map(|g| gb(g.mt).to_string().len()).max().unwrap_or(2);
    let gb_of = |g: &crate::parse::Gpu| format!("{:>3}/{:>tw$}G", gb(g.mu), gb(g.mt), tw = tw);
    let max_gb = snap.gpus.iter().map(|g| str_w(&gb_of(g))).max().unwrap_or(5);
    let vram_content = if show_membar { BAR_MIN + 1 + max_gb } else { max_gb }; // 块条+空格1+GB
    // 列内容宽 = max(表头, 各行)
    let mut w = [0usize; 6];
    for (i, hdr) in headers.iter().enumerate() {
        w[i] = str_w(hdr);
    }
    for g in &snap.gpus {
        w[0] = w[0].max(str_w(&g.idx));
        w[1] = w[1].max(str_w(&g.name));
        w[2] = w[2].max(vram_content);
        w[3] = w[3].max(str_w(&format!("{}%", g.util)));
        w[4] = w[4].max(str_w(&format!("{}°C", g.temp)));
        w[5] = w[5].max(str_w(&format!("{}/{}W", g.pw, g.plim)));
    }
    // 剩余宽度做成列间等间距(左右各留 1)
    let content_sum: usize = w.iter().sum();
    let mut avail = iw.saturating_sub(content_sum + 2);
    let ngaps = 5usize;
    // 宽屏时列距不能无限摊大(160 列时卡号与名称隔 17 格,读一行要来回扫):
    // 宽屏时先把列距超出 GAP_MAX 的部分挪给显存条,让条稍长更细腻;条封顶 BAR_MAX,
    // 再多的宽度仍平均摊回列距 —— 不封顶的话 220 列时条长约 120 格,一大片 █ 很难看。
    let mut bar_w = BAR_MIN;
    if show_membar && avail > ngaps * GAP_MAX {
        let grow = (avail - ngaps * GAP_MAX).min(BAR_MAX - BAR_MIN);
        bar_w += grow;
        w[2] += grow;
        avail -= grow;
    }
    let gap = (avail / ngaps).max(1);
    let extra = if avail >= ngaps { avail % ngaps } else { 0 };
    let gap_at = |i: usize| " ".repeat(gap + if i < extra { 1 } else { 0 });

    // 单格 → 多 span(显存用量含块条;其余单 span 已对齐补齐)
    let cell_spans = |i: usize, text_spans: Vec<Span<'static>>, cur_w: usize| -> Vec<Span<'static>> {
        // text_spans 已是该列内容;补齐到 w[i](按对齐)
        let pad_n = w[i].saturating_sub(cur_w);
        let mut out = Vec::new();
        match aligns[i] {
            Alignment::Right => {
                if pad_n > 0 {
                    out.push(Span::raw(" ".repeat(pad_n)));
                }
                out.extend(text_spans);
            }
            Alignment::Center => {
                let l = pad_n / 2;
                if l > 0 {
                    out.push(Span::raw(" ".repeat(l)));
                }
                out.extend(text_spans);
                if pad_n - l > 0 {
                    out.push(Span::raw(" ".repeat(pad_n - l)));
                }
            }
            _ => {
                out.extend(text_spans);
                if pad_n > 0 {
                    out.push(Span::raw(" ".repeat(pad_n)));
                }
            }
        }
        out
    };
    let assemble = |cells: Vec<Vec<Span<'static>>>| -> Vec<Span<'static>> {
        let mut spans = vec![Span::raw(" ")];
        for (i, c) in cells.into_iter().enumerate() {
            spans.extend(c);
            if i < 5 {
                spans.push(Span::raw(gap_at(i)));
            }
        }
        spans
    };

    let mut lines: Vec<Line> = Vec::new();
    // 表头
    let head_cells: Vec<Vec<Span>> = (0..6)
        .map(|i| {
            cell_spans(i, vec![Span::styled(headers[i].to_string(), hdr_style())], str_w(headers[i]))
        })
        .collect();
    lines.push(Line::from(assemble(head_cells)));
    lines.push(hrule(iw));

    for g in &snap.gpus {
        let mratio = if g.mt > 0 { g.mu * 100 / g.mt } else { 0 };
        // g.hot 已在采样端做过迟滞(≥85 亮,<82 灭),这里直接用,不会闪
        let idx_style = Style::default().add_modifier(Modifier::BOLD);
        // 显存用量:块条 + GB
        let gb = gb_of(g);
        let mut vram: Vec<Span> = Vec::new();
        let mut vw = 0;
        if show_membar {
            vram.extend(cell_bar(mratio as f64, bar_w));
            vram.push(Span::raw(" "));
            vw += bar_w + 1;
        }
        vw += str_w(&gb);
        vram.push(Span::styled(gb, pct_style(mratio as f64)));

        let cells: Vec<Vec<Span>> = vec![
            cell_spans(0, vec![Span::styled(g.idx.clone(), idx_style)], str_w(&g.idx)),
            cell_spans(1, vec![Span::styled(g.name.clone(), Style::default())], str_w(&g.name)),
            cell_spans(2, vram, vw),
            cell_spans(3, vec![Span::styled(format!("{}%", g.util), pct_style(g.util as f64))], str_w(&format!("{}%", g.util))),
            {
                let t = format!("{}°C", g.temp);
                let cw = str_w(&t);
                // 高温只高亮温度这一格(整行反色太晃眼)
                let st = if g.hot {
                    Style::default().fg(Color::Red).add_modifier(Modifier::REVERSED | Modifier::BOLD)
                } else {
                    temp_style(g.temp)
                };
                cell_spans(4, vec![Span::styled(t, st)], cw)
            },
            {
                let pw_pct = if g.plim > 0 { (g.pw * 100 / g.plim) as f64 } else { 0.0 };
                let t = format!("{}/{}W", g.pw, g.plim);
                let cw = str_w(&t);
                cell_spans(5, vec![Span::styled(t, pct_style(pw_pct))], cw)
            },
        ];
        lines.push(Line::from(assemble(cells)));
    }
    f.render_widget(Paragraph::new(lines), inner);
}

fn render_gpu_procs(f: &mut Frame, area: Rect, snap: &Snapshot, me: &str, budget: usize) {
    // 无竖线(SIMPLE_HEAVY 风格);第一列=序号(无列名,1 字宽的左 gutter);
    // 表头下粗 ━ 横线;卡间用细 ─ 分隔;COMMAND 末列按宽省略。
    let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for p in &snap.gpu_procs {
        *counts.entry(p.gpu.clone()).or_insert(0) += 1;
    }
    // budget = 可用的内容行数(进程行 + 卡间分隔线)。放不下就少列几行,但必须在标题
    // 说清楚 —— 默默少显示正是这次要修的那类 bug。
    let need = snap.gpu_procs.len() + counts.len().saturating_sub(1);
    let mut block = panel("GPU 进程", Color::Yellow);
    if budget < need {
        block = block.title_top(
            Line::from(format!(" 共 {} · 窗口太小,只显示部分 ", snap.gpu_procs.len()))
                .right_aligned(),
        );
    }
    let inner = block.inner(area);
    f.render_widget(block, area);
    let iw = inner.width as usize;

    // 列:idx(gutter) PID USER GPU% VRAM CPU% TIME COMMAND
    let (w_pid, w_user, w_gpu, w_vram, w_cpu, w_time) = (7, 9, 5, 7, 6, 7); // w_cpu=6:满载可达 11200%
    // 行布局:1空 + idx(1) + 2空(gutter) + 各列(列间 1 空) + COMMAND
    // 表头/行的固定前缀宽度(到 COMMAND 前)
    let fixed = 1 + 1 + 2 + w_pid + 1 + w_user + 1 + w_gpu + 1 + w_vram + 1 + w_cpu + 1 + w_time + 1;
    let cmd_avail = iw.saturating_sub(fixed + 1); // +1:行尾也留 1 格,和行首的缩进对称

    let mut lines: Vec<Line> = Vec::new();
    // 表头(序号列空白)
    lines.push(Line::from(vec![
        Span::raw(" "),
        Span::raw(" "),      // idx 占位(无列名)
        Span::raw("  "),     // gutter
        Span::styled(pad("PID", w_pid, Alignment::Right), hdr_style()),
        Span::raw(" "),
        Span::styled(pad("USER", w_user, Alignment::Left), hdr_style()),
        Span::raw(" "),
        Span::styled(pad("GPU%", w_gpu, Alignment::Right), hdr_style()),
        Span::raw(" "),
        Span::styled(pad("VRAM", w_vram, Alignment::Right), hdr_style()),
        Span::raw(" "),
        Span::styled(pad("CPU%", w_cpu, Alignment::Right), hdr_style()),
        Span::raw(" "),
        Span::styled(pad("TIME", w_time, Alignment::Right), hdr_style()),
        Span::raw(" "),
        Span::styled("COMMAND", hdr_style()),
    ]));
    lines.push(hrule(iw)); // 表头下粗横线

    let mut seen: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut prev: Option<String> = None;
    let mut used = 0usize; // 已用的内容行数(含卡间线),不能超 budget
    for p in &snap.gpu_procs {
        let sep = prev.as_ref().is_some_and(|pv| pv != &p.gpu);
        if used + 1 + usize::from(sep) > budget {
            break;
        }
        if sep {
            // 与表头粗线同样内缩 1 格,三者(表头/分隔线/数据)同版心
            lines.push(Line::from(vec![
                Span::raw(" "),
                Span::styled("─".repeat(iw.saturating_sub(2)), dim()),
            ])); // 卡间细横线
            used += 1;
        }
        used += 1;
        prev = Some(p.gpu.clone());
        let c = seen.entry(p.gpu.clone()).or_insert(0);
        *c += 1;
        let mid = (counts[&p.gpu] + 1) / 2;
        let show_g = if *c == mid { p.gpu.clone() } else { String::new() };
        let base = me_style(&p.user, me).unwrap_or_default();
        let (sm_txt, sm_st) = if p.sm == "-" || p.sm.is_empty() {
            ("-".to_string(), dim())
        } else {
            (format!("{}%", p.sm), pct_style(pi(&p.sm)))
        };
        let cmd = truncate_w(&crate::parse::shorten_cmd(&p.cmd, home()), cmd_avail);
        let spans: Vec<Span> = vec![
            Span::raw(" "),
            Span::styled(pad(&show_g, 1, Alignment::Center), Style::default().add_modifier(Modifier::BOLD)),
            Span::raw("  "),
            Span::styled(pad(&p.pid, w_pid, Alignment::Right), base),
            Span::raw(" "),
            Span::styled(pad(&p.user, w_user, Alignment::Left), base),
            Span::raw(" "),
            Span::styled(pad(&sm_txt, w_gpu, Alignment::Right), sm_st),
            Span::raw(" "),
            // 与上方"显存用量"同单位(G),不必再心算 ÷1024;复用 CPU 表 RES 列的
            // 同一套格式化(fmt_rss 吃 KiB,故 MiB×1024),≥1G 显示 66.3G、以下仍显示 924M
            Span::styled(
                pad(&crate::parse::fmt_rss(crate::parse::pi(&p.fb) * 1024), w_vram, Alignment::Right),
                Style::default().fg(Color::Cyan),
            ),
            Span::raw(" "),
            // 固定默认色:既不跟行高亮,也不上阈值色。看 GPU 时不该被 CPU 的颜色分神,
            // 要看 CPU 占用有下面专门的 CPU 进程表(那里才按阈值绿/黄/红)。
            Span::styled(
                pad(&format!("{}%", p.pcpu), w_cpu, Alignment::Right),
                Style::default(),
            ),
            Span::raw(" "),
            Span::styled(pad(&p.etime, w_time, Alignment::Right), dim()),
            Span::raw(" "),
            Span::styled(cmd, base),
        ];
        lines.push(Line::from(spans));
    }
    f.render_widget(Paragraph::new(lines), inner);
}

/// CPU 进程表(SIMPLE_HEAVY:表头对齐 + 全宽 ━ 横线 + 行,无竖线)。
fn cpu_lines<'a>(procs: &[&CpuProc], me: &str, with_swap: bool, inner_w: usize, sort: SortKey, rev: bool)
    -> Vec<Line<'a>> {
    // 列宽
    let (w_pid, w_user, w_cpu, w_mem, w_res, w_swap, w_time) = (7, 10, 6, 5, 6, 6, 7); // w_cpu=6:满载可达 11200%
    let fixed = w_pid + w_user + w_cpu + w_mem + w_res + w_time + if with_swap { w_swap } else { 0 };
    let ncols = if with_swap { 8 } else { 7 };
    // 行首缩进 4 格与 GPU 进程表对齐(那边是 1空+卡号1+2空),两张表的
    // PID/USER/TIME/COMMAND 边界随之对上,上下读成一张表,按 [c] 切页也不横跳。
    let lead = 4usize;
    let cmd_w = inner_w.saturating_sub(lead + fixed + (ncols - 1) + 1); // 末尾 +1:与行首缩进对称
    let sp = || Span::raw(" ");

    // 表头(列名 + 对齐)
    let mut head_cols: Vec<(&str, usize, Alignment)> = vec![
        ("PID", w_pid, Alignment::Right),
        ("USER", w_user, Alignment::Left),
        ("CPU%", w_cpu, Alignment::Right),
        ("MEM%", w_mem, Alignment::Right),
        ("RES", w_res, Alignment::Right),
    ];
    if with_swap {
        head_cols.push(("SWAP", w_swap, Alignment::Right));
    }
    head_cols.push(("TIME", w_time, Alignment::Right));

    let mut lines: Vec<Line> = Vec::new();
    let mut hs: Vec<Span> = vec![Span::raw(" ".repeat(lead))];
    for (name, wd, al) in &head_cols {
        // 当前排序列:列名后标 ▼(降序)/▲(升序)
        let name = if *name == sort.column() {
            format!("{}{}", name, if rev { "▲" } else { "▼" })
        } else {
            name.to_string()
        };
        hs.push(Span::styled(pad(&name, *wd, *al), hdr_style()));
        hs.push(sp());
    }
    hs.push(Span::styled("COMMAND", hdr_style()));
    lines.push(Line::from(hs));
    lines.push(hrule(inner_w));

    for p in procs {
        let base = me_style(&p.user, me).unwrap_or_default();
        let mut spans: Vec<Span> = vec![Span::raw(" ".repeat(lead))];
        spans.push(Span::styled(pad(&p.pid, w_pid, Alignment::Right), base));
        spans.push(sp());
        spans.push(Span::styled(pad(&p.user, w_user, Alignment::Left), base));
        spans.push(sp());
        spans.push(Span::styled(pad(&format!("{}%", p.pcpu), w_cpu, Alignment::Right), pct_style(pi(&p.pcpu))));
        spans.push(sp());
        // MEM%/RES 用默认色,不跟行高亮:高亮只标"这行是谁的"(PID/USER/COMMAND),
        // 指标列各自表达自己 —— 与 GPU 进程表同一规律
        spans.push(Span::styled(pad(&format!("{}%", p.pmem), w_mem, Alignment::Right), Style::default()));
        spans.push(sp());
        spans.push(Span::styled(
            pad(&crate::parse::fmt_rss(p.rss), w_res, Alignment::Right),
            Style::default(),
        ));
        spans.push(sp());
        if with_swap {
            let (txt, st) = if p.swap == 0 {
                ("-".to_string(), dim())
            } else {
                (crate::parse::fmt_rss(p.swap), Style::default().fg(Color::Yellow))
            };
            spans.push(Span::styled(pad(&txt, w_swap, Alignment::Right), st));
            spans.push(sp());
        }
        spans.push(Span::styled(pad(&p.etime, w_time, Alignment::Right), dim()));
        spans.push(sp());
        spans.push(Span::styled(truncate_w(&crate::parse::shorten_cmd(&p.cmd, home()), cmd_w), base));
        lines.push(Line::from(spans));
    }
    lines
}

fn home() -> &'static str {
    use std::sync::OnceLock;
    static HOME: OnceLock<String> = OnceLock::new();
    HOME.get_or_init(|| std::env::var("HOME").unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collect::{CpuProc, GpuProc, Snapshot};
    use crate::parse::Gpu;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn mk_snap(ngpu: usize, ngproc: usize, ncproc: usize, sw_total: f64) -> Snapshot {
        let gpus = (0..ngpu)
            .map(|i| Gpu {
                idx: i.to_string(),
                name: "A800 80GB".into(),
                temp: 60 + (i as i64) * 10,
                util: 50,
                mu: 40000,
                mt: 81920,
                pw: 200,
                plim: 300,
                hot: i == 2,
            })
            .collect();
        let gpu_procs = (0..ngproc)
            .map(|i| GpuProc {
                gpu: (i % ngpu.max(1)).to_string(),
                pid: (1000 + i).to_string(),
                user: "u".into(),
                sm: if i % 3 == 0 { "-".into() } else { "50".into() },
                fb: "1000".into(),
                pcpu: "100".into(),
                etime: "1h2m".into(),
                cmd: "/opt/conda/bin/python train.py --flag /home/x/中文路径/data".into(),
            })
            .collect();
        let cpu_procs = (0..ncproc)
            .map(|i| CpuProc {
                pid: (2000 + i).to_string(),
                user: "u".into(),
                pcpu: "100".into(),
                pmem: "1.0".into(),
                rss: 100000,
                swap: (i as i64) * 50000,
                etime: "5m".into(),
                age: 300,
                cmd: "python y.py".into(),
            })
            .collect();
        Snapshot {
            gpus,
            gpu_procs,
            cpu_procs,
            cpu: 40.0,
            mem: (98.0, 256.0),
            swap: (sw_total * 0.4, sw_total, sw_total > 0.0),
            net: (1.0, 2.0),
            uptime: 50.0 * 86400.0 + 4.0 * 3600.0,
            load: (13.48, 18.18, 26.75),
            ncpu: 112,
            gpu_wait: false,
            gpu_age: 0.5,
            driver: "570.211.01".into(),
            cuda: "12.8".into(),
        }
    }

    fn draw(snap: &Snapshot, w: u16, h: u16, mode: Mode, rev: bool) { draw_f(snap, w, h, mode, rev, None, None) }

    fn draw_f(snap: &Snapshot, w: u16, h: u16, mode: Mode, rev: bool, filter: Option<&Filter>, typing: Option<&str>) {
        let backend = TestBackend::new(w, h);
        let mut term = Terminal::new(backend).unwrap();
        let paused = rev; // 顺带覆盖 paused 两种取值
        term.draw(|f| render(f, snap, mode, rev, SortKey::Cpu, &mut Scroll::default(), "u", "host",
                         "2026-06-30 00:00:00", paused, filter, typing))
            .unwrap();
    }

    #[test]
    fn smoke_variants() {
        let snaps = [mk_snap(2, 3, 5, 61.0), mk_snap(0, 0, 0, 0.0), mk_snap(4, 12, 60, 61.0), mk_snap(8, 0, 1, 0.0)];
        for snap in &snaps {
            for &(w, h) in &[(50u16, 18u16), (80, 24), (120, 30), (160, 40), (220, 50)] {
                for mode in [Mode::Full, Mode::Cpu] {
                    for rev in [false, true] {
                        draw(snap, w, h, mode, rev);
                    }
                }
            }
        }
    }

    #[test]
    fn t_filter_hit() {
        let u = Filter::User("user01".into());
        assert!(u.hit("user01", "python train.py"));
        assert!(!u.hit("user010", "x"));          // 精确匹配,不是前缀
        assert!(!u.hit("user02", "/home/user01/a.py")); // 别人跑我路径下的脚本,不算我的
        let t = Filter::Text("PyThOn".into());
        assert!(t.hit("bob", "/usr/bin/python3 a.py")); // 命令命中,不分大小写
        assert!(t.hit("pythonuser", "sleep"));          // 用户名命中
        assert!(!t.hit("bob", "sleep 1"));
    }

    #[test]
    fn t_cell_bar() {
        // 任何比例下,画出的字符总数都必须正好等于列宽,否则整行会错位
        for w in [1usize, 5, 10, 24] {
            for p in 0..=100 {
                let n: usize = cell_bar(p as f64, w)
                    .iter()
                    .map(|s| s.content.chars().count())
                    .sum();
                assert_eq!(n, w, "pct={p} width={w}");
            }
        }
        let txt = |p: f64, w: usize| -> String {
            cell_bar(p, w).iter().map(|s| s.content.to_string()).collect()
        };
        assert_eq!(txt(0.0, 4), "░░░░");
        assert_eq!(txt(100.0, 4), "████");
        assert_eq!(txt(50.0, 4), "██░░");
        // 分辨率:同样 10 格,整块只能分出 11 种画面,渐变块(每格 4 档)能分出 30+ 种
        let distinct: std::collections::BTreeSet<String> =
            (0..=100).map(|p| txt(p as f64, 10)).collect();
        assert!(distinct.len() > 25, "只分出 {} 档", distinct.len());
        // 每个填充字符都必须铺满整格 —— 八分块 ▌ 只填半格,会在填充与空档之间露出背景色
        for p in 0..=100 {
            assert!(
                txt(p as f64, 10).chars().all(|c| "░▒▓█".contains(c)),
                "pct={p} 出现了不铺满整格的字符"
            );
        }
    }

    #[test]
    fn t_swap_style() {
        let red = Style::default().fg(Color::Red);
        // 实测过的误报场景:16.4G/61G 被占,但换页 0.00 MB/s、PSI 全 0 —— 该是"正常"的绿,
        // 不是警告(旧规则在这里报黄)
        assert_eq!(swap_style(16.4 / 61.0 * 100.0, false), (pct_style(26.9), ""));
        assert_eq!(swap_style(26.9, false).0, Style::default().fg(Color::Green));
        // 空交换不刷存在感
        assert_eq!(swap_style(0.0, false).0, dim());
        // 占用很高:余量真的不多了
        assert_eq!(swap_style(90.0, false).0, Style::default().fg(Color::Red));
        // 正在换页:压过一切
        assert_eq!(swap_style(5.0, true), (red, " ⇅"));
    }

    #[test]
    fn t_load_style() {
        let (g, y, r) = (
            Style::default().fg(Color::Green),
            Style::default().fg(Color::Yellow),
            Style::default().fg(Color::Red),
        );
        // 阈值:<0.7×核 绿,0.7~1.0× 黄,≥1.0× 红(以 100 核为参照)
        assert_eq!(load_style(0.0, 100), g);
        assert_eq!(load_style(69.0, 100), g);
        assert_eq!(load_style(70.0, 100), y);
        assert_eq!(load_style(99.9, 100), y);
        assert_eq!(load_style(100.0, 100), r);
        assert_eq!(load_style(250.0, 100), r);
    }

    #[test]
    fn smoke_filter_and_typing() {
        let snap = mk_snap(4, 6, 30, 61.0);
        let filters = [
            None,
            Some(Filter::User("u".into())),      // 命中全部(mk_snap 里 user 都是 "u")
            Some(Filter::User("nobody".into())), // 命中 0 条:面板不能消失
            Some(Filter::Text("python".into())),
        ];
        for fl in &filters {
            for typ in [None, Some(""), Some("py")] {
                for &(w, h) in &[(60u16, 20u16), (120, 30), (200, 45)] {
                    for mode in [Mode::Full, Mode::Cpu] {
                        draw_f(&snap, w, h, mode, false, fl.as_ref(), typ);
                    }
                }
            }
        }
    }

    fn screen(snap: &Snapshot, w: u16, h: u16) -> Vec<String> {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| render(f, snap, Mode::Full, false, SortKey::Cpu, &mut Scroll::default(), "u", "host",
                             "now", false, None, None))
            .unwrap();
        let buf = term.backend().buffer().clone();
        // 宽字符(中文)后面跟一个占位格,拼字符串时跳过它
        (0..h)
            .map(|y| {
                let mut line = String::new();
                let mut x = 0;
                while x < w {
                    let sym = buf[(x, y)].symbol();
                    line.push_str(sym);
                    x += sym.chars().next().map_or(1, disp_w) as u16;
                }
                line
            })
            .collect()
    }

    #[test]
    fn t_cpu_panel_fills_tall_terminal() {
        // 大终端:CPU 进程面板要用满剩余高度,不能封顶 10 行后底下空一片
        let snap = mk_snap(4, 4, 60, 61.0);
        let s = screen(&snap, 160, 45);
        let title = s.iter().find(|l| l.contains("共 60 · 显示")).expect("CPU 面板标题");
        let n: usize = title.split("显示 ").nth(1).unwrap().split_whitespace().next().unwrap().parse().unwrap();
        assert!(n > 10, "只显示 {n} 行");
        // 最后一行是提示行,倒数第二行应是面板下边框(中间没有空行)
        assert!(s[s.len() - 2].starts_with('╰'), "面板下方仍有空行:{:?}", s[s.len() - 2]);
    }

    #[test]
    fn t_gpu_overview_bar_width() {
        // 显存条:宽屏时加长,但封顶 BAR_MAX(220 列时不能拉成一大片 █)
        let snap = mk_snap(4, 0, 5, 61.0);
        let bar_len = |w: u16| -> usize {
            let s = screen(&snap, w, 45);
            let row = s.iter().find(|l| l.contains("A800 80GB")).unwrap().clone();
            row.chars().filter(|c| "░▒▓█".contains(*c)).count()
        };
        for w in [100u16, 160, 220] {
            assert_eq!(bar_len(w), BAR_MAX, "w={w}");
        }
    }

    #[test]
    fn t_gpu_stale_and_wait() {
        let mut snap = mk_snap(4, 2, 5, 61.0);
        let has = |snap: &Snapshot, t: &str| screen(snap, 160, 45).iter().any(|l| l.contains(t));
        assert!(!has(&snap, "数据停在"), "正常时不该有告警");
        snap.gpu_age = 7.2;
        assert!(has(&snap, "数据停在 7 秒前"));
        // 还没拿到第一份数据:说"读取中",不能说"无 GPU"
        let mut snap = mk_snap(0, 0, 5, 61.0);
        snap.gpu_wait = true;
        assert!(has(&snap, "正在读取显卡"));
        assert!(!has(&snap, "无 NVIDIA GPU"));
    }

    #[test]
    fn t_sort_keys() {
        let mut snap = mk_snap(0, 0, 0, 0.0);
        let mk = |pid: &str, rss: i64, age: i64| CpuProc {
            pid: pid.into(), user: "u".into(), pcpu: "0".into(), pmem: "0".into(),
            rss, swap: 0, etime: "-".into(), age, cmd: "x".into(),
        };
        // 采样端给的顺序就是 CPU% 降序:a b c
        snap.cpu_procs = vec![mk("a", 10, 300), mk("b", 30, 100), mk("c", 20, 200)];
        let pids = |k| cpu_view(&snap, None, k).iter().map(|p| p.pid.clone()).collect::<Vec<_>>();
        assert_eq!(pids(SortKey::Cpu), ["a", "b", "c"]);
        assert_eq!(pids(SortKey::Mem), ["b", "c", "a"]);
        assert_eq!(pids(SortKey::Time), ["a", "c", "b"]);
        assert_eq!(SortKey::Cpu.next().next().next(), SortKey::Cpu);
    }

    #[test]
    fn t_scroll_clamped() {
        // 60 个进程、45 行高:一页 39 行,top 最多 21;按 End(usize::MAX)不能越界或 panic
        let snap = mk_snap(0, 0, 60, 0.0);
        let mut term = Terminal::new(TestBackend::new(120, 45)).unwrap();
        for (want_top, start) in [(0, 0), (21, usize::MAX), (21, 30), (5, 5)] {
            let mut sc = Scroll { top: start, page: 0 };
            term.draw(|f| render(f, &snap, Mode::Cpu, false, SortKey::Mem, &mut sc, "u", "h", "t",
                                 false, None, None)).unwrap();
            assert_eq!((sc.top, sc.page), (want_top, 39), "start={start}");
        }
    }

    #[test]
    fn t_hint_line_keeps_quit() {
        let text = |cpu: bool, w: usize| -> String {
            hint_line(false, None, cpu, w).spans.iter().map(|s| s.content.to_string()).collect()
        };
        for cpu in [false, true] {
            for w in [60usize, 80, 120, 200] {
                let t = text(cpu, w);
                assert!(str_w(&t) <= w, "w={w} 溢出:{t}");
                assert!(t.contains("[q] 退出"), "w={w} 丢了退出:{t}");
            }
        }
        // 宽屏时一项都不省
        assert!(text(true, 200).contains("翻页") && text(true, 200).contains("[r] 反序"));
    }

    #[test]
    fn smoke_edge() {
        let mut snap = mk_snap(1, 1, 1, 0.0);
        snap.mem = (0.0, 0.0);
        draw(&snap, 120, 30, Mode::Full, false);
        draw(&snap, 120, 30, Mode::Cpu, false);
    }
}
