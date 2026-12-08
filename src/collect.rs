// 采样:读 /proc + NVML,组装 Snapshot。对照 Python 版 read_* / _sampler。
use crate::parse::*;
use nvml_wrapper::Nvml;
use nvml_wrapper::enum_wrappers::device::TemperatureSensor;
use nvml_wrapper::enums::device::UsedGpuMemory;
use std::collections::HashMap;
use std::fs;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use std::time::Instant;

#[derive(Debug, Clone)]
pub struct GpuProc {
    pub gpu: String,
    pub pid: String,
    pub user: String,
    pub sm: String,
    pub fb: String,
    pub pcpu: String,
    pub etime: String,
    pub cmd: String,
}

#[derive(Debug, Clone)]
pub struct CpuProc {
    pub pid: String,
    pub user: String,
    pub pcpu: String,
    pub pmem: String,
    pub rss: i64,
    pub swap: i64,
    pub etime: String,
    /// 已运行秒数(etime 的数值版,按运行时长排序用)
    pub age: i64,
    pub cmd: String,
}

#[derive(Debug, Clone)]
pub struct Snapshot {
    pub gpus: Vec<Gpu>,
    pub gpu_procs: Vec<GpuProc>,
    pub cpu_procs: Vec<CpuProc>,
    pub cpu: f64,
    pub mem: (f64, f64),
    pub swap: (f64, f64, bool),
    pub net: (f64, f64),
    pub uptime: f64,
    pub load: (f64, f64, f64),
    /// 逻辑核数,用作负载着色的分母。数 /proc/stat 的 cpuN 行 ——
    /// available_parallelism() 会跟着 taskset/cgroup 的亲和性缩小(实测 taskset -c 0-7 → 8),
    /// 而 /proc/loadavg 始终是全机口径,两者一除会把负载判成一路超载。
    pub ncpu: usize,
    /// NVML 线程还没交出第一份数据(驱动初始化特别慢时),GPU 面板显示"读取中"而非"无 GPU"
    pub gpu_wait: bool,
    /// 显卡数据是多少秒前读到的。驱动卡住时数字会停住,要让人看得出来。
    pub gpu_age: f64,
    pub driver: String,
    pub cuda: String,
}

fn read_file(path: &str) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

/// 从 NVML 读驱动 + CUDA 版本(进程内调用,μs 级,瞬时)。
/// CUDA 原始值形如 12080 → "12.8"(major = /1000,minor = (%1000)/10)。
pub fn read_driver_cuda(nvml: &Nvml) -> (String, String) {
    let driver = nvml.sys_driver_version().unwrap_or_default();
    let cuda = nvml
        .sys_cuda_driver_version()
        .map(|v| format!("{}.{}", v / 1000, (v % 1000) / 10))
        .unwrap_or_default();
    (driver, cuda)
}

/// 规整 GPU 名称:去 "NVIDIA " 前缀与 " PCIe" 后缀(与旧 CSV 解析行为一致)。
fn clean_name(name: &str) -> String {
    name.replace("NVIDIA ", "")
        .replace(" PCIe", "")
        .trim()
        .to_string()
}

/// 一次遍历 /proc 得到的单进程原始信息。
pub struct RawProc {
    pub pid: String,
    pub stat: PidStat,
    pub uid: u32,
    pub swap: i64,
    pub cmd: String,
}

/// 遍历 /proc,每个进程只读一次 stat;用户进程再各读一次 status(uid、VmSwap)和 cmdline。
/// 原来是自己读一遍 stat 算 CPU%、再起 ps 把同样的文件读一遍、再读一遍 status 取 swap,
/// 光 ps 就要 ~45ms/帧。内核线程(本机 1600 个进程里占大半)读完 stat 就结束:
/// 它们 uid 恒为 0、没有 cmdline 也没有 VmSwap。
pub fn scan_procs() -> Vec<RawProc> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir("/proc") else {
        return out;
    };
    for e in rd.flatten() {
        let pid = e.file_name().to_string_lossy().into_owned();
        if pid.is_empty() || !pid.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        // 任何一步读失败都只是进程刚好退出了,跳过即可
        let Some(stat) = fs::read_to_string(format!("/proc/{}/stat", pid))
            .ok()
            .and_then(|t| parse_pid_stat(&t))
        else {
            continue;
        };
        let (uid, swap, cmd) = if stat.kthread {
            (0, 0, format!("[{}]", stat.comm))
        } else {
            let Ok(status) = fs::read_to_string(format!("/proc/{}/status", pid)) else {
                continue;
            };
            let (uid, swap) = parse_pid_status(&status);
            let raw = fs::read(format!("/proc/{}/cmdline", pid)).unwrap_or_default();
            (uid.unwrap_or(0), swap, cmdline_str(&raw, &stat.comm))
        };
        out.push(RawProc { pid, stat, uid, swap, cmd });
    }
    out
}

pub fn jiffies_of(procs: &[RawProc]) -> HashMap<String, i64> {
    procs.iter().map(|p| (p.pid.clone(), p.stat.jiffies)).collect()
}

/// uid → 用户名。走 getpwuid_r(经 NSS,LDAP/sssd 用户也查得到),结果缓存:
/// 用户名不会在运行中变,每帧上千个进程逐个查太浪费。查不到就显示 uid 数字(同 ps)。
fn user_name(uid: u32, cache: &mut HashMap<u32, String>) -> String {
    cache
        .entry(uid)
        .or_insert_with(|| unsafe {
            let mut pw: libc::passwd = std::mem::zeroed();
            let mut buf = vec![0 as libc::c_char; 4096];
            let mut res: *mut libc::passwd = std::ptr::null_mut();
            let rc = libc::getpwuid_r(uid, &mut pw, buf.as_mut_ptr(), buf.len(), &mut res);
            if rc == 0 && !res.is_null() && !pw.pw_name.is_null() {
                std::ffi::CStr::from_ptr(pw.pw_name).to_string_lossy().into_owned()
            } else {
                uid.to_string()
            }
        })
        .clone()
}

/// 从 NVML 读每张卡的概览(温度/利用率/显存/功耗)。全程进程内调用,μs~ms 级,不起子进程。
pub fn read_gpus(nvml: &Nvml) -> Vec<Gpu> {
    let n = nvml.device_count().unwrap_or(0);
    let mut out = Vec::new();
    for i in 0..n {
        let Ok(dev) = nvml.device_by_index(i) else {
            continue;
        };
        let name = dev.name().map(|s| clean_name(&s)).unwrap_or_default();
        let temp = dev.temperature(TemperatureSensor::Gpu).unwrap_or(0) as i64;
        let util = dev.utilization_rates().map(|u| u.gpu).unwrap_or(0) as i64;
        let (mu, mt) = dev
            .memory_info()
            .map(|m| ((m.used / 1024 / 1024) as i64, (m.total / 1024 / 1024) as i64))
            .unwrap_or((0, 0));
        let pw = dev.power_usage().unwrap_or(0) as i64 / 1000; // mW → W
        let plim = dev.enforced_power_limit().unwrap_or(0) as i64 / 1000;
        out.push(Gpu {
            idx: i.to_string(),
            name,
            temp,
            util,
            mu,
            mt,
            pw,
            plim,
            hot: false, // 由 Sampler 带迟滞地填,单帧无从判断
        });
    }
    out
}

/// NVML 报上来的一个 GPU 计算进程:(卡号, pid, 显存 MiB, SM%)。
pub type GpuRaw = (String, u32, i64, String);

/// 从 NVML 读 GPU 计算进程(按卡):每进程显存 + SM%。
pub fn read_gpu_raw(nvml: &Nvml) -> Vec<GpuRaw> {
    let n = nvml.device_count().unwrap_or(0);
    let mut raw: Vec<GpuRaw> = Vec::new();
    for i in 0..n {
        let Ok(dev) = nvml.device_by_index(i) else {
            continue;
        };
        // 每进程 SM%:近窗口样本,同 pid 取最新时间戳那条;无样本/报错则留空。
        let mut sm_of: HashMap<u32, (u64, u32)> = HashMap::new();
        if let Ok(samples) = dev.process_utilization_stats(None) {
            for s in samples {
                let e = sm_of.entry(s.pid).or_insert((0, 0));
                if s.timestamp >= e.0 {
                    *e = (s.timestamp, s.sm_util);
                }
            }
        }
        if let Ok(procs) = dev.running_compute_processes() {
            for p in procs {
                let fb = match p.used_gpu_memory {
                    UsedGpuMemory::Used(b) => (b / 1024 / 1024) as i64,
                    UsedGpuMemory::Unavailable => 0,
                };
                let sm = sm_of
                    .get(&p.pid)
                    .map(|(_, u)| u.to_string())
                    .unwrap_or_else(|| "-".into());
                raw.push((i.to_string(), p.pid, fb, sm));
            }
        }
    }
    raw
}

/// NVML 进程 + 全机进程表 → GPU 进程行。user/etime/cmd/CPU% 都直接取全机那次扫描的结果,
/// 不再另起 ps,也不重复算 CPU%。
pub fn build_gpu_procs(raw: &[GpuRaw], cpu_procs: &[CpuProc]) -> Vec<GpuProc> {
    let info: HashMap<&str, &CpuProc> = cpu_procs.iter().map(|p| (p.pid.as_str(), p)).collect();
    let mut procs: Vec<GpuProc> = raw
        .iter()
        .map(|(gpu, pid, fb, sm)| {
            let pid = pid.to_string();
            // 查不到:进程在两次读取之间退出了,或在别的 PID 命名空间(容器)里
            let (user, pcpu, etime, cmd) = match info.get(pid.as_str()) {
                Some(p) => (p.user.clone(), p.pcpu.clone(), p.etime.clone(), p.cmd.clone()),
                None => ("?".into(), "0".into(), "-".into(), "-".into()),
            };
            GpuProc { gpu: gpu.clone(), pid, user, sm: sm.clone(), fb: fb.to_string(), pcpu, etime, cmd }
        })
        .collect();
    // 按卡分组:卡号升序;卡内按 PID 稳定排序
    procs.sort_by_key(|p| (pi(&p.gpu), pi(&p.pid)));
    procs
}

/// NVML 后台线程交出的最新一份显卡数据。
#[derive(Clone, Default)]
pub struct GpuData {
    /// 交出过第一份数据(或已确认没有 NVML)
    pub ready: bool,
    pub gpus: Vec<Gpu>,
    pub procs: Vec<GpuRaw>,
    pub driver: String,
    pub cuda: String,
    /// 这份数据读完的时刻
    pub at: Option<Instant>,
}

/// 显卡数据单独一个线程读。NVML 调用时快时慢:实测这台机器(persistence mode 关着、
/// 0 号卡同时跑着两个大进程)上同一个查询有时 8ms、有时 1.3s,连 nvidia-smi 都要 1.2~1.5s。
/// 放在主采样里,整帧(CPU、内存、进程表)都得陪它等;拆出来后显卡慢只影响 GPU 面板。
fn spawn_gpu_reader() -> Arc<Mutex<GpuData>> {
    let shared = Arc::new(Mutex::new(GpuData::default()));
    let out = shared.clone();
    std::thread::spawn(move || {
        let Ok(nvml) = Nvml::init() else {
            out.lock().unwrap().ready = true; // 无驱动库/无卡:GPU 面板说明"不可用"
            return;
        };
        let (driver, cuda) = read_driver_cuda(&nvml);
        loop {
            let t = Instant::now();
            // 单次读取 panic 也不弄垮线程,保留上一份
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                (read_gpus(&nvml), read_gpu_raw(&nvml))
            }));
            if let Ok((gpus, procs)) = r {
                *out.lock().unwrap() = GpuData {
                    ready: true,
                    gpus,
                    procs,
                    driver: driver.clone(),
                    cuda: cuda.clone(),
                    at: Some(Instant::now()),
                };
            }
            std::thread::sleep(Duration::from_millis(800).saturating_sub(t.elapsed()));
        }
    });
    shared
}

/// 全量返回(不截断):按用户筛选必须在完整集合上做,
/// 否则筛的是"全局前 N 名里恰好属于该用户的那几条",会静默漏掉大部分。
pub fn read_cpu_procs(
    raws: Vec<RawProc>,
    prev: &HashMap<String, i64>,
    dt: f64,
    uptime: f64,
    mem_total_kb: i64,
    users: &mut HashMap<u32, String>,
) -> Vec<CpuProc> {
    let mut procs: Vec<(f64, CpuProc)> = raws
        .into_iter()
        .map(|r| {
            let pcpu = proc_cpu_pct(prev.get(&r.pid).copied(), Some(r.stat.jiffies), dt);
            let rss = r.stat.rss_pages * PAGE_KB;
            // 同 ps:%MEM = RSS / MemTotal,保留 1 位小数(截断)
            let pmem = if mem_total_kb > 0 { (rss * 1000 / mem_total_kb) as f64 / 10.0 } else { 0.0 };
            // 与 ps 同样的取整:两项各自取整后再相减(先减再取整会比 ps 少 1 秒)
            let age = (uptime as i64 - (r.stat.start as f64 / CLK_TCK) as i64).max(0);
            let p = CpuProc {
                pid: r.pid,
                user: user_name(r.uid, users),
                pcpu: format!("{:.0}", pcpu),
                pmem: format!("{:.1}", pmem),
                rss,
                swap: r.swap,
                etime: fmt_etime(age),
                age,
                cmd: r.cmd,
            };
            (pcpu, p)
        })
        .collect();
    procs.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    procs.into_iter().map(|(_, p)| p).collect()
}

pub struct Sampler {
    prev_stat: (i64, i64),
    prev_net: (i64, i64),
    prev_vm: (i64, i64),
    prev_j: HashMap<String, i64>,
    t_prev: Instant,
    /// NVML 后台线程的输出(见 spawn_gpu_reader)
    gpu: Arc<Mutex<GpuData>>,
    ncpu: usize,
    /// uid → 用户名缓存
    users: HashMap<u32, String>,
    /// 各卡上一帧的高温状态,用于迟滞判定(卡号 → 是否已告警)。
    hot: HashMap<String, bool>,
}

impl Sampler {
    pub fn new() -> Self {
        let gpu = spawn_gpu_reader();
        // 等第一份显卡数据(最多 3s),否则首帧会先显示"无 NVIDIA GPU"、再突然冒出几张卡。
        // 这里在采样线程里,不挡界面(界面那时显示"正在采样…")。
        let t = Instant::now();
        while !gpu.lock().unwrap().ready && t.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(20));
        }
        Sampler {
            prev_stat: parse_proc_stat(&read_file("/proc/stat")),
            prev_net: parse_net_dev(&read_file("/proc/net/dev")),
            prev_vm: parse_vmstat(&read_file("/proc/vmstat")),
            prev_j: jiffies_of(&scan_procs()),
            t_prev: Instant::now(),
            gpu,
            ncpu: read_file("/proc/stat")
                .lines()
                .filter(|l| l.starts_with("cpu") && l.as_bytes().get(3).is_some_and(u8::is_ascii_digit))
                .count()
                .max(1),
            users: HashMap::new(),
            hot: HashMap::new(),
        }
    }

    pub fn sample(&mut self) -> Snapshot {
        let cur_stat = parse_proc_stat(&read_file("/proc/stat"));
        let cur_net = parse_net_dev(&read_file("/proc/net/dev"));
        let (mu, mt, sw_used, sw_total) = parse_meminfo(&read_file("/proc/meminfo"));
        let cur_vm = parse_vmstat(&read_file("/proc/vmstat"));
        let raws = scan_procs();
        let cur_j = jiffies_of(&raws);
        let now = Instant::now();
        let dt = now.duration_since(self.t_prev).as_secs_f64();
        let cpu = cpu_percent(self.prev_stat, cur_stat);
        let net = net_speed(self.prev_net, cur_net, dt);
        // 换页速率 MB/s:(pswpin+pswpout 增量)× 页大小;>0.5 视为正在换页
        let sw_io = if dt > 0.0 {
            (cur_vm.0 - self.prev_vm.0 + cur_vm.1 - self.prev_vm.1) as f64 * PAGE_KB as f64
                / 1024.0
                / dt
        } else {
            0.0
        };
        let uptime = parse_uptime(&read_file("/proc/uptime"));
        let mem_total_kb = (mt * 1024.0 * 1024.0) as i64;
        let cpu_procs = read_cpu_procs(raws, &self.prev_j, dt, uptime, mem_total_kb, &mut self.users);
        let g = self.gpu.lock().unwrap().clone(); // 只拷贝,不在锁里做事
        let gpu_procs = build_gpu_procs(&g.procs, &cpu_procs);
        let mut gpus = g.gpus;
        // 高温告警的迟滞判定:≥85 点亮,要掉到 <82 才熄灭。
        // 温度骑在单一阈值上会每帧来回穿越,告警就会一闪一闪。
        for g in &mut gpus {
            let was = self.hot.get(&g.idx).copied().unwrap_or(false);
            g.hot = if was { g.temp >= 82 } else { g.temp >= 85 };
            self.hot.insert(g.idx.clone(), g.hot);
        }
        let load = parse_loadavg(&read_file("/proc/loadavg"));
        self.prev_stat = cur_stat;
        self.prev_net = cur_net;
        self.prev_vm = cur_vm;
        self.prev_j = cur_j;
        self.t_prev = now;
        Snapshot {
            gpus,
            gpu_procs,
            cpu_procs,
            cpu,
            mem: (mu, mt),
            swap: (sw_used, sw_total, sw_io > 0.5),
            net,
            uptime,
            load,
            ncpu: self.ncpu,
            gpu_wait: !g.ready,
            gpu_age: g.at.map_or(0.0, |t| t.elapsed().as_secs_f64()),
            driver: g.driver,
            cuda: g.cuda,
        }
    }
}

