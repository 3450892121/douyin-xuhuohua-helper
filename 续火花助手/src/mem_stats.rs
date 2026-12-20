use serde::Serialize;
use std::{
    collections::{HashMap, HashSet},
    mem::size_of,
    process,
};
use windows::{
    core::{Owned, Result},
    Win32::{
        Foundation::ERROR_NO_MORE_FILES,
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
                TH32CS_SNAPPROCESS,
            },
            ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX},
            Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
        },
    },
};

#[derive(Clone, Copy, Serialize, Default, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Memory {
    pub working_set_mb: f64,
    pub private_usage_mb: f64,
}
impl Memory {
    fn add(&mut self, rhs: Self) {
        self.working_set_mb += rhs.working_set_mb;
        self.private_usage_mb += rhs.private_usage_mb;
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Row {
    pid: u32,
    parent_pid: u32,
    name: String,
    memory: Option<Memory>,
}
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub pid: u32,
    pub main: Memory,
    pub children: Vec<Row>,
    pub children_count: usize,
    pub descendants: Memory,
    pub webview_count: usize,
    pub webview: Memory,
    pub total: Memory,
    pub unreadable: usize,
}

impl Snapshot {
    pub fn summary(&self) -> String {
        format!("PID {} · 主进程 {:.1}/{:.1} MB · WebView2 ×{} {:.1}/{:.1} MB · 合计 {:.1}/{:.1} MB (工作集/专用，未读 {})",
            self.pid,self.main.working_set_mb,self.main.private_usage_mb,
            self.webview_count,self.webview.working_set_mb,self.webview.private_usage_mb,
            self.total.working_set_mb,self.total.private_usage_mb,self.unreadable)
    }
}

fn memory(pid: u32) -> Result<Memory> {
    // Both Win32 handles are owned and closed on every return path.
    unsafe {
        let handle = Owned::new(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)?);
        let mut m = PROCESS_MEMORY_COUNTERS_EX {
            cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
            ..Default::default()
        };
        K32GetProcessMemoryInfo(*handle, (&raw mut m).cast(), m.cb).ok()?;
        Ok(Memory {
            working_set_mb: m.WorkingSetSize as f64 / 1048576.0,
            private_usage_mb: m.PrivateUsage as f64 / 1048576.0,
        })
    }
}

type Tree = HashMap<u32, Vec<(u32, String)>>;
fn process_tree() -> Result<Tree> {
    let mut tree = Tree::new();
    unsafe {
        let snapshot = Owned::new(CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)?);
        let mut e = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        Process32FirstW(*snapshot, &mut e)?;
        loop {
            let end = e
                .szExeFile
                .iter()
                .position(|c| *c == 0)
                .unwrap_or(e.szExeFile.len());
            tree.entry(e.th32ParentProcessID).or_default().push((
                e.th32ProcessID,
                String::from_utf16_lossy(&e.szExeFile[..end]),
            ));
            match Process32NextW(*snapshot, &mut e) {
                Ok(()) => (),
                Err(err) if err.code() == ERROR_NO_MORE_FILES.to_hresult() => break,
                Err(err) => return Err(err),
            }
        }
    }
    Ok(tree)
}

fn collect(
    pid: u32,
    main: Memory,
    mut tree: Tree,
    read: impl Fn(u32) -> Option<Memory>,
) -> Snapshot {
    let mut result = Snapshot {
        pid,
        main,
        children: vec![],
        children_count: 0,
        descendants: Memory::default(),
        webview_count: 0,
        webview: Memory::default(),
        total: main,
        unreadable: 0,
    };
    let mut stack = vec![pid];
    let mut seen = HashSet::from([pid]);
    while let Some(parent_pid) = stack.pop() {
        for (child, name) in tree.remove(&parent_pid).unwrap_or_default() {
            if !seen.insert(child) {
                continue;
            }
            stack.push(child);
            let memory = read(child);
            let is_webview = name.eq_ignore_ascii_case("msedgewebview2.exe");
            if is_webview {
                result.webview_count += 1;
            }
            if let Some(m) = memory {
                if is_webview {
                    result.webview.add(m);
                }
                result.descendants.add(m);
                result.total.add(m);
            } else {
                // A renderer can disappear between the snapshot and OpenProcess.
                result.unreadable += 1;
            }
            result.children.push(Row {
                pid: child,
                parent_pid,
                name,
                memory,
            });
        }
    }
    result.children_count = result.children.len();
    result
}

pub fn snapshot() -> Result<Snapshot> {
    let pid = process::id();
    Ok(collect(pid, memory(pid)?, process_tree()?, |child| {
        memory(child).ok()
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn live_self_memory() {
        let s = snapshot().unwrap();
        assert_eq!(s.pid, process::id());
        assert!(s.main.working_set_mb > 0.0 && s.main.private_usage_mb > 0.0);
        assert!(s.total.working_set_mb >= s.main.working_set_mb);
    }
    #[test]
    fn only_own_tree_and_no_double_counting() {
        let tree = Tree::from([
            (
                1,
                vec![(2, "worker".into()), (3, "MSEDGEWEBVIEW2.EXE".into())],
            ),
            (2, vec![(4, "msedgewebview2.exe".into())]),
            (4, vec![(1, "cycle".into())]),
            (99, vec![(5, "msedgewebview2.exe".into())]),
        ]);
        let m = Memory {
            working_set_mb: 1.,
            private_usage_mb: 2.,
        };
        let s = collect(1, m, tree, |pid| (pid != 2).then_some(m));
        assert_eq!((s.children_count, s.webview_count, s.unreadable), (3, 2, 1));
        assert_eq!(
            (s.webview.working_set_mb, s.total.private_usage_mb),
            (2., 6.)
        );
    }
}
