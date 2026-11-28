use std::ffi::c_void;

use libproc::file_info::{pidfdinfo, ProcFDInfo, ProcFDType};
use libproc::net_info::{SocketFDInfo, SocketInfoKind, TcpSIState};

use crate::error::{Result, SweeperError};
use crate::process::ports_native::{
    dedup_pairs, kernel_buffer_fits, next_kernel_buffer_bytes, tcp_listen_port_from_insi_lport,
};

const PROC_ALL_PIDS: u32 = 1;
const PROC_PIDLISTFDS: i32 = 1;

unsafe extern "C" {
    fn proc_listpids(type_: u32, typeinfo: u32, buffer: *mut c_void, buffersize: i32) -> i32;
    fn proc_pidinfo(pid: i32, flavor: i32, arg: u64, buffer: *mut c_void, buffersize: i32) -> i32;
}

fn list_pids() -> Result<Vec<i32>> {
    let mut buffer_bytes: i32 = 4096;
    loop {
        let mut buf = vec![0u8; buffer_bytes as usize];
        let returned =
            unsafe { proc_listpids(PROC_ALL_PIDS, 0, buf.as_mut_ptr().cast(), buffer_bytes) };
        if returned <= 0 {
            return Err(SweeperError::Lsof("proc_listpids failed".into()));
        }
        if kernel_buffer_fits(returned, buffer_bytes) {
            let count = returned as usize / std::mem::size_of::<i32>();
            let mut pids = Vec::with_capacity(count);
            let (chunks, _) = buf[..count * 4].as_chunks::<4>();
            for chunk in chunks {
                let pid = i32::from_ne_bytes(*chunk);
                if pid > 0 {
                    pids.push(pid);
                }
            }
            return Ok(pids);
        }
        match next_kernel_buffer_bytes(returned, buffer_bytes) {
            Some(next) => buffer_bytes = next,
            None => {
                return Err(SweeperError::Lsof(
                    "proc_listpids buffer could not grow to fit".into(),
                ));
            }
        }
    }
}

fn list_fds(pid: i32) -> Vec<ProcFDInfo> {
    let fd_size = std::mem::size_of::<ProcFDInfo>();
    let mut count = 64usize;
    loop {
        let byte_len = fd_size.saturating_mul(count);
        if byte_len > i32::MAX as usize {
            return Vec::new();
        }
        let buffer_bytes = byte_len as i32;
        let mut fds = Vec::with_capacity(count);
        for _ in 0..count {
            fds.push(ProcFDInfo {
                proc_fd: 0,
                proc_fdtype: 0,
            });
        }
        let returned = unsafe {
            proc_pidinfo(
                pid,
                PROC_PIDLISTFDS,
                0,
                fds.as_mut_ptr().cast(),
                buffer_bytes,
            )
        };
        if returned <= 0 {
            return Vec::new();
        }
        if kernel_buffer_fits(returned, buffer_bytes) {
            fds.truncate(returned as usize / fd_size);
            return fds;
        }
        match next_kernel_buffer_bytes(returned, buffer_bytes) {
            Some(next) => {
                let next_count = next as usize / fd_size;
                if next_count <= count {
                    fds.truncate(returned as usize / fd_size);
                    return fds;
                }
                count = next_count;
            }
            None => {
                let written = (returned as usize).min(byte_len) / fd_size;
                fds.truncate(written);
                return fds;
            }
        }
    }
}

fn listen_port(pid: i32, fd: i32) -> Option<u16> {
    let socket = pidfdinfo::<SocketFDInfo>(pid, fd).ok()?;
    if !matches!(
        SocketInfoKind::from(socket.psi.soi_kind),
        SocketInfoKind::Tcp
    ) {
        return None;
    }
    let tcp = unsafe { socket.psi.soi_proto.pri_tcp };
    if !matches!(TcpSIState::from(tcp.tcpsi_state), TcpSIState::Listen) {
        return None;
    }
    tcp_listen_port_from_insi_lport(tcp.tcpsi_ini.insi_lport)
}

pub fn listening_ports() -> Result<Vec<(u16, u32)>> {
    let pids = list_pids()?;
    let mut pairs = Vec::new();
    for pid in pids {
        let pid_u = u32::try_from(pid).unwrap_or(0);
        if pid_u == 0 {
            continue;
        }
        for fdinfo in list_fds(pid) {
            if !matches!(ProcFDType::from(fdinfo.proc_fdtype), ProcFDType::Socket) {
                continue;
            }
            if let Some(port) = listen_port(pid, fdinfo.proc_fd) {
                pairs.push((port, pid_u));
            }
        }
    }
    Ok(dedup_pairs(pairs))
}

pub fn pids_for_port(port: u16) -> Result<Vec<u32>> {
    let mut pids: Vec<u32> = listening_ports()?
        .into_iter()
        .filter(|(candidate, _)| *candidate == port)
        .map(|(_, pid)| pid)
        .collect();
    pids.sort_unstable();
    pids.dedup();
    Ok(pids)
}
