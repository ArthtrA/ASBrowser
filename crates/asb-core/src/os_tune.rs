use tracing::info;

#[derive(Debug, Clone)]
pub struct HardwareTuneReport {
    pub logical_cores: usize,
    pub high_priority_applied: bool,
    pub eco_qos_disabled: bool,
    pub timer_1ms_applied: bool,
}

/// Configures the OS scheduler, Windows EcoQoS power throttling, and multimedia timer
/// so ASB and its embedded web engine run at peak priority like a 3D game.
pub fn apply_game_mode_tuning() -> HardwareTuneReport {
    let logical_cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(8);

    #[cfg(windows)]
    let (high_priority_applied, eco_qos_disabled, timer_1ms_applied) = apply_windows_tuning();

    #[cfg(not(windows))]
    let (high_priority_applied, eco_qos_disabled, timer_1ms_applied) = (false, false, false);

    let report = HardwareTuneReport {
        logical_cores,
        high_priority_applied,
        eco_qos_disabled,
        timer_1ms_applied,
    };

    info!(
        cores = report.logical_cores,
        high_priority = report.high_priority_applied,
        eco_qos_disabled = report.eco_qos_disabled,
        timer_1ms = report.timer_1ms_applied,
        "Applied game-mode OS hardware tuning"
    );

    report
}

#[cfg(windows)]
fn apply_windows_tuning() -> (bool, bool, bool) {
    use windows_sys::Win32::Media::timeBeginPeriod;
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, ProcessPowerThrottling, SetPriorityClass, SetProcessInformation,
        HIGH_PRIORITY_CLASS, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_STATE,
    };

    unsafe {
        let proc_handle = GetCurrentProcess();
        let high_prio = SetPriorityClass(proc_handle, HIGH_PRIORITY_CLASS) != 0;

        let mut throttling = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
            StateMask: 0, // Disable Windows Efficiency Mode / EcoQoS throttling
        };
        let eco_off = SetProcessInformation(
            proc_handle,
            ProcessPowerThrottling,
            (&mut throttling as *mut PROCESS_POWER_THROTTLING_STATE).cast(),
            std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        ) != 0;

        let timer_ok = timeBeginPeriod(1) == 0;
        (high_prio, eco_off, timer_ok)
    }
}

/// Scans the process tree rooted at ASB and disables Windows 11 Efficiency Mode (EcoQoS)
/// while raising priority on all child WebView2 renderer/GPU/network processes.
pub fn boost_descendant_processes() -> usize {
    #[cfg(windows)]
    {
        boost_windows_descendants()
    }
    #[cfg(not(windows))]
    {
        0
    }
}

#[cfg(windows)]
fn boost_windows_descendants() -> usize {
    use std::collections::{HashMap, HashSet, VecDeque};
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcessId, OpenProcess, ProcessPowerThrottling, SetPriorityClass,
        SetProcessInformation, HIGH_PRIORITY_CLASS, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_STATE,
        PROCESS_SET_INFORMATION,
    };

    let root_pid = unsafe { GetCurrentProcessId() };
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snap == INVALID_HANDLE_VALUE {
        return 0;
    }

    let mut children_map: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;

    if unsafe { Process32FirstW(snap, &mut entry) } != 0 {
        loop {
            children_map
                .entry(entry.th32ParentProcessID)
                .or_default()
                .push(entry.th32ProcessID);
            if unsafe { Process32NextW(snap, &mut entry) } == 0 {
                break;
            }
        }
    }
    unsafe { CloseHandle(snap) };

    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    queue.push_back(root_pid);
    visited.insert(root_pid);

    let mut boosted = 0usize;
    while let Some(pid) = queue.pop_front() {
        if let Some(kids) = children_map.get(&pid) {
            for &child_pid in kids {
                if !visited.insert(child_pid) {
                    continue;
                }
                queue.push_back(child_pid);

                unsafe {
                    let handle = OpenProcess(PROCESS_SET_INFORMATION, 0, child_pid);
                    if !handle.is_null() {
                        let _ = SetPriorityClass(handle, HIGH_PRIORITY_CLASS);
                        let mut throttling = PROCESS_POWER_THROTTLING_STATE {
                            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
                            ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
                            StateMask: 0,
                        };
                        let ok = SetProcessInformation(
                            handle,
                            ProcessPowerThrottling,
                            (&mut throttling as *mut PROCESS_POWER_THROTTLING_STATE).cast(),
                            std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
                        );
                        if ok != 0 {
                            boosted += 1;
                        }
                        CloseHandle(handle);
                    }
                }
            }
        }
    }
    boosted
}
