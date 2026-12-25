//! Какие программы запущены и какие порты они слушают на самом деле. Работает только в Windows.

use std::{
    ffi::OsString,
    net::{Ipv4Addr, SocketAddrV4},
    os::windows::ffi::OsStringExt,
    path::PathBuf,
};

use windows_sys::Win32::{
    Foundation::{CloseHandle, INVALID_HANDLE_VALUE, NO_ERROR},
    NetworkManagement::IpHelper::{
        GetExtendedTcpTable, MIB_TCPROW_OWNER_PID, TCP_TABLE_OWNER_PID_LISTENER,
    },
    Networking::WinSock::AF_INET,
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
            TH32CS_SNAPPROCESS,
        },
        Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW},
    },
};

/// Номера запущенных программ, имя файла которых подходит. Имя приходит в нижнем регистре.
pub fn find(wanted: impl Fn(&str) -> bool) -> Vec<u32> {
    let mut found = vec![];
    // SAFETY: структура обычная, её размер указан, а снимок закрывается ровно один раз.
    unsafe {
        let all = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if all == INVALID_HANDLE_VALUE {
            return found;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        let mut more = Process32FirstW(all, &mut entry);
        while more != 0 {
            let name = &entry.szExeFile;
            let len = name.iter().position(|c| *c == 0).unwrap_or(name.len());
            if wanted(&String::from_utf16_lossy(&name[..len]).to_lowercase()) {
                found.push(entry.th32ProcessID);
            }
            more = Process32NextW(all, &mut entry);
        }
        CloseHandle(all);
    }
    found
}

/// Файл запущенной программы. Для чужих и защищённых процессов Windows его не говорит.
pub fn exe(pid: u32) -> Option<PathBuf> {
    let mut path = [0u16; 1024];
    let mut len = path.len() as u32;
    // SAFETY: длина буфера передана, а процесс закрывается ровно один раз.
    let ok = unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return None;
        }
        let ok = QueryFullProcessImageNameW(process, 0, path.as_mut_ptr(), &mut len);
        CloseHandle(process);
        ok
    };
    (ok != 0).then(|| OsString::from_wide(&path[..len as usize]).into())
}

/// Адреса, на которых эти программы принимают соединения TCP.
pub fn listening(pids: &[u32]) -> Vec<SocketAddrV4> {
    // Таблица могла вырасти между двумя вызовами, поэтому пробуем несколько раз.
    let mut table: Vec<u32> = vec![0; 1024];
    for _ in 0..5 {
        let mut size = (table.len() * 4) as u32;
        // SAFETY: размер буфера передан, выравнивание `u32` подходит для строк таблицы.
        let result = unsafe {
            GetExtendedTcpTable(
                table.as_mut_ptr().cast(),
                &mut size,
                0,
                AF_INET as u32,
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            )
        };
        if result == NO_ERROR {
            const ROW: usize = size_of::<MIB_TCPROW_OWNER_PID>() / 4;
            // Строка: состояние, свой адрес, свой порт, чужой адрес, чужой порт, номер процесса.
            let rows = table[1..].as_chunks::<ROW>().0.iter();
            return rows
                .take(table[0] as usize)
                .filter(|r| pids.contains(&r[5]))
                .map(|r| {
                    let ip = Ipv4Addr::from(r[1].to_ne_bytes());
                    SocketAddrV4::new(ip, u16::from_be(r[2] as u16))
                })
                .collect();
        }
        table = vec![0; size as usize / 4 + 256];
    }
    vec![]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sees_itself() {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let me = std::env::current_exe().unwrap();
        let name = me.file_name().unwrap().to_string_lossy().to_lowercase();
        let pids = find(|n| n == name);
        assert!(pids.contains(&std::process::id()));
        assert_eq!(exe(std::process::id()), Some(me));
        let std::net::SocketAddr::V4(addr) = server.local_addr().unwrap() else {
            unreachable!()
        };
        assert!(listening(&[std::process::id()]).contains(&addr));
        assert!(!listening(&[]).contains(&addr));
    }
}
