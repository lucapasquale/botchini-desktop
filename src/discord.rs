const APPS: [&str; 5] =
    ["Discord.exe", "DiscordPTB.exe", "DiscordCanary.exe", "DiscordDevelopment.exe", "Vesktop.exe"];

pub struct Process {
    pub pid: u32,
    pub parent: u32,
    pub name: String,
}

pub fn find(processes: &[Process]) -> Result<Option<u32>, String> {
    let is_discord = |process: &&Process| APPS.iter().any(|app| app.eq_ignore_ascii_case(&process.name));
    let discord: Vec<&Process> = processes.iter().filter(is_discord).collect();
    let mut roots = discord.iter().filter(|process| discord.iter().all(|other| other.pid != process.parent));
    match (roots.next(), roots.next()) {
        (Some(_), Some(_)) => Err("more than one Discord app is open, close one to share sound".into()),
        (root, _) => Ok(root.map(|process| process.pid)),
    }
}

#[cfg(windows)]
pub fn running() -> Result<Option<u32>, String> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::*;

    let mut processes = Vec::new();
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)
            .map_err(|e| format!("could not look for Discord: {e}"))?;
        let mut entry = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut more = Process32FirstW(snapshot, &mut entry);
        while more.is_ok() {
            let len = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
            processes.push(Process {
                pid: entry.th32ProcessID,
                parent: entry.th32ParentProcessID,
                name: String::from_utf16_lossy(&entry.szExeFile[..len]),
            });
            more = Process32NextW(snapshot, &mut entry);
        }
        let _ = CloseHandle(snapshot);
    }
    if processes.is_empty() {
        return Err("could not look for Discord".into());
    }
    find(&processes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn processes(list: &[(u32, u32, &str)]) -> Vec<Process> {
        list.iter().map(|&(pid, parent, name)| Process { pid, parent, name: name.into() }).collect()
    }

    #[test]
    fn finds_the_process_that_owns_the_others() {
        let open = processes(&[(3, 2, "Discord.exe"), (2, 1, "discord.exe"), (1, 0, "explorer.exe"), (4, 2, "Discord.exe")]);
        assert_eq!(find(&open), Ok(Some(2)));
        assert_eq!(find(&processes(&[(1, 0, "explorer.exe")])), Ok(None));
    }

    #[test]
    fn refuses_two_discords() {
        assert!(find(&processes(&[(2, 1, "Discord.exe"), (3, 1, "DiscordCanary.exe")])).is_err());
    }
}
