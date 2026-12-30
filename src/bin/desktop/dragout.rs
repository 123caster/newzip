//! Windows 原生文件拖出（OLE 拖放）。
//!
//! 通过 `SHParseDisplayName` 解析路径、`SHCreateDataObject` 构造外壳数据对象，
//! 再用 `SHDoDragDrop` 发起无源窗口的拖放，全程不经过剪贴板，也不执行任何路径。
//! 非 Windows 平台仅提供返回错误的占位实现。

#![allow(clippy::upper_case_acronyms)]

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::ptr;

    type HRESULT = i32;
    type ULONG = u32;
    type UINT = u32;
    type DWORD = u32;
    #[cfg(test)]
    type BOOL = i32;
    type HANDLE = *mut c_void;
    type LPCWSTR = *const u16;

    const S_OK: HRESULT = 0;
    const S_FALSE: HRESULT = 1;
    const RPC_E_CHANGED_MODE: HRESULT = 0x8001_0106u32 as i32;

    const DRAGDROP_S_DROP: HRESULT = 0x0004_0100;
    const DRAGDROP_S_CANCEL: HRESULT = 0x0004_0101;

    const DROPEFFECT_COPY: DWORD = 1;
    #[cfg(test)]
    const DVASPECT_CONTENT: DWORD = 1;
    #[cfg(test)]
    const TYMED_HGLOBAL: DWORD = 1;
    /// 读取 `CF_HDROP` 时的一次性上限：文件个数与单个路径长度。
    #[cfg(test)]
    const MAX_HDROP_FILES: UINT = 4096;
    #[cfg(test)]
    const MAX_HDROP_LEN: UINT = 32767;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct GUID {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    const IID_IDATAOBJECT: GUID = GUID {
        data1: 0x0000_010e,
        data2: 0,
        data3: 0,
        data4: [0xC0, 0, 0, 0, 0, 0, 0, 0x46],
    };

    #[repr(C)]
    struct ITEMIDLIST {
        _private: [u8; 0],
    }

    #[cfg(test)]
    #[repr(C)]
    struct DVTARGETDEVICE {
        _private: [u8; 0],
    }

    #[cfg(test)]
    #[repr(C)]
    struct FORMATETC {
        cf_format: u16,
        ptd: *mut DVTARGETDEVICE,
        dw_aspect: DWORD,
        lindex: i32,
        tymed: DWORD,
    }

    #[cfg(test)]
    #[repr(C)]
    struct STGMEDIUM {
        tymed: DWORD,
        /// `union { HBITMAP / HGLOBAL / HENHMETAFILE / ... }`，统一按指针宽度存放。
        data: usize,
        punk_for_release: *mut c_void,
    }

    #[repr(C)]
    struct IDataObject {
        vtbl: *const IDataObjectVtbl,
    }

    /// 正式构建只需要 `Release`；其余虚表槽仅供测试读取 `CF_HDROP` 时使用。
    #[allow(dead_code)]
    #[repr(C)]
    struct IDataObjectVtbl {
        query_interface:
            unsafe extern "system" fn(*mut IDataObject, *const GUID, *mut *mut c_void) -> HRESULT,
        add_ref: unsafe extern "system" fn(*mut IDataObject) -> ULONG,
        release: unsafe extern "system" fn(*mut IDataObject) -> ULONG,
        #[cfg(test)]
        get_data:
            unsafe extern "system" fn(*mut IDataObject, *mut FORMATETC, *mut STGMEDIUM) -> HRESULT,
        #[cfg(test)]
        get_data_here:
            unsafe extern "system" fn(*mut IDataObject, *mut FORMATETC, *mut STGMEDIUM) -> HRESULT,
        #[cfg(test)]
        query_get_data: unsafe extern "system" fn(*mut IDataObject, *const FORMATETC) -> HRESULT,
        #[cfg(test)]
        get_canonical_format_etc: unsafe extern "system" fn(
            *mut IDataObject,
            *const FORMATETC,
            *mut FORMATETC,
        ) -> HRESULT,
        #[cfg(test)]
        set_data: unsafe extern "system" fn(
            *mut IDataObject,
            *const FORMATETC,
            *mut STGMEDIUM,
            BOOL,
        ) -> HRESULT,
        #[cfg(test)]
        enum_format_etc:
            unsafe extern "system" fn(*mut IDataObject, DWORD, *mut *mut c_void) -> HRESULT,
        #[cfg(test)]
        d_advise: unsafe extern "system" fn(
            *mut IDataObject,
            *mut FORMATETC,
            DWORD,
            *mut c_void,
            *mut DWORD,
        ) -> HRESULT,
        #[cfg(test)]
        d_unadvise: unsafe extern "system" fn(*mut IDataObject, DWORD) -> HRESULT,
        #[cfg(test)]
        enum_d_advise: unsafe extern "system" fn(*mut IDataObject, *mut *mut c_void) -> HRESULT,
    }

    #[link(name = "ole32")]
    unsafe extern "system" {
        fn OleInitialize(pv_reserved: *mut c_void) -> HRESULT;
        fn OleUninitialize();
        fn CoTaskMemFree(pv: *mut c_void);
        #[cfg(test)]
        fn ReleaseStgMedium(pmedium: *mut STGMEDIUM);
    }

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn SHParseDisplayName(
            psz_name: LPCWSTR,
            pbc: *mut c_void,
            ppidl: *mut *mut ITEMIDLIST,
            sfgao_in: DWORD,
            psfgao_out: *mut DWORD,
        ) -> HRESULT;
        fn SHCreateDataObject(
            pidl_folder: *const ITEMIDLIST,
            cidl: UINT,
            apidl: *const *const ITEMIDLIST,
            pdt_inner: *mut IDataObject,
            riid: *const GUID,
            ppv: *mut *mut c_void,
        ) -> HRESULT;
        fn SHDoDragDrop(
            hwnd: HANDLE,
            pdata: *mut IDataObject,
            pdrop: *mut c_void,
            dw_ok_effects: DWORD,
            pdw_effect: *mut DWORD,
        ) -> HRESULT;
        fn ILFindChild(
            pidl_parent: *const ITEMIDLIST,
            pidl_child: *const ITEMIDLIST,
        ) -> *mut ITEMIDLIST;
        #[cfg(test)]
        fn DragQueryFileW(hdrop: isize, i_file: UINT, lpsz_file: *mut u16, cch: UINT) -> UINT;
    }

    fn to_wide(path: &Path) -> Result<Vec<u16>, String> {
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        if wide.is_empty() || wide.contains(&0) {
            return Err(format!("路径无效：{}", path.display()));
        }
        wide.push(0);
        Ok(wide)
    }

    /// 按路径组件逐字节比较两条路径（不访问文件系统，也不忽略大小写）。
    fn same_path(a: &Path, b: &Path) -> bool {
        a == b
    }

    /// `OleInitialize` 的 RAII 守卫：只要调用返回成功码（S_OK 或 S_FALSE），
    /// 本守卫都负责配对执行一次 `OleUninitialize`。
    struct OleGuard;

    impl OleGuard {
        fn acquire() -> Result<Self, String> {
            // SAFETY: 保留参数必须为空指针。
            let hr = unsafe { OleInitialize(ptr::null_mut()) };
            match hr {
                // S_FALSE 表示线程已由宿主初始化，但本次调用仍增加一次引用计数，
                // 因此同样需要配对调用 OleUninitialize。
                S_OK | S_FALSE => Ok(Self),
                RPC_E_CHANGED_MODE => Err(
                    "当前线程的 COM 套间类型不兼容，无法发起 OLE 拖放（0x80010106）".to_string(),
                ),
                other => Err(format!("OleInitialize 失败：0x{:08X}", other as u32)),
            }
        }
    }

    impl Drop for OleGuard {
        fn drop(&mut self) {
            // SAFETY: 与本守卫成功执行的 OleInitialize 一一对应。
            unsafe { OleUninitialize() };
        }
    }

    /// `CoTaskMemFree` 释放的绝对 PIDL。
    struct Pidl(*mut ITEMIDLIST);

    impl Drop for Pidl {
        fn drop(&mut self) {
            // SAFETY: 指针来自 SHParseDisplayName，尚未释放。
            unsafe { CoTaskMemFree(self.0.cast()) };
        }
    }

    struct DataObject {
        ptr: *mut IDataObject,
    }

    impl Drop for DataObject {
        fn drop(&mut self) {
            // SAFETY: ptr 由 SHCreateDataObject 返回且仍持有一个引用。
            unsafe { ((*(*self.ptr).vtbl).release)(self.ptr) };
        }
    }

    impl DataObject {
        /// 读取 `CF_HDROP` 中的全部路径。仅供单元测试使用，不会触发任何交互。
        #[cfg(test)]
        fn read_hdrop(&self) -> Result<Vec<PathBuf>, String> {
            use std::ffi::OsString;
            use std::os::windows::ffi::OsStringExt;

            const CF_HDROP: u16 = 15;

            let mut format_etc = FORMATETC {
                cf_format: CF_HDROP,
                ptd: ptr::null_mut(),
                dw_aspect: DVASPECT_CONTENT,
                lindex: -1,
                tymed: TYMED_HGLOBAL,
            };
            let mut medium = STGMEDIUM {
                tymed: 0,
                data: 0,
                punk_for_release: ptr::null_mut(),
            };
            // SAFETY: 传入合法的 FORMATETC / STGMEDIUM 指针；介质在函数末尾统一释放。
            let hr = unsafe {
                ((*(*self.ptr).vtbl).get_data)(self.ptr, &raw mut format_etc, &raw mut medium)
            };
            if hr < 0 {
                return Err(format!("IDataObject::GetData 失败：0x{:08X}", hr as u32));
            }

            let mut paths = Vec::new();
            // SAFETY: medium 来自 GetData，其 HGLOBAL 句柄本身即可作为 HDROP 传给
            // `DragQueryFileW`；查询与读取都只读该介质，结束时统一释放。
            unsafe {
                let hdrop = medium.data as isize;
                if hdrop == 0 {
                    ReleaseStgMedium(&mut medium);
                    return Err("CF_HDROP 介质为空".to_string());
                }
                let count = DragQueryFileW(hdrop, u32::MAX, ptr::null_mut(), 0);
                if count > MAX_HDROP_FILES {
                    ReleaseStgMedium(&mut medium);
                    return Err(format!("CF_HDROP 文件个数异常（{count}）"));
                }
                for index in 0..count {
                    let len = DragQueryFileW(hdrop, index, ptr::null_mut(), 0);
                    if len == 0 {
                        continue;
                    }
                    if len > MAX_HDROP_LEN {
                        ReleaseStgMedium(&mut medium);
                        return Err(format!("CF_HDROP 路径异常长（{len} 个字符）"));
                    }
                    let mut buffer = vec![0u16; len as usize + 1];
                    let copied =
                        DragQueryFileW(hdrop, index, buffer.as_mut_ptr(), buffer.len() as UINT);
                    buffer.truncate(copied as usize);
                    paths.push(PathBuf::from(OsString::from_wide(&buffer)));
                }
                ReleaseStgMedium(&mut medium);
            }
            Ok(paths)
        }
    }

    /// 一次拖出所需的全部资源；字段按声明顺序释放，先放数据对象再放 PIDL 与 OLE。
    struct Prepared {
        data: DataObject,
        _parent: Pidl,
        _children: Vec<Pidl>,
        _ole: OleGuard,
    }

    impl Prepared {
        fn build(paths: &[PathBuf]) -> Result<Self, String> {
            if paths.is_empty() {
                return Err("没有可拖出的路径".to_string());
            }
            let ole = OleGuard::acquire()?;

            let first_parent = paths[0]
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .ok_or_else(|| format!("路径缺少父目录：{}", paths[0].display()))?;

            for path in paths {
                if !path.is_absolute() {
                    return Err(format!("仅支持绝对路径：{}", path.display()));
                }
                let parent = path
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .ok_or_else(|| format!("路径缺少父目录：{}", path.display()))?;
                if !same_path(parent, first_parent) {
                    return Err("仅支持同一目录下的多个路径".to_string());
                }
                if path.file_name().is_none() {
                    return Err(format!("路径缺少文件名：{}", path.display()));
                }
                if !path.exists() {
                    return Err(format!("路径不存在：{}", path.display()));
                }
            }

            let parent_wide = to_wide(first_parent)?;
            let mut parent_pidl: *mut ITEMIDLIST = ptr::null_mut();
            // SAFETY: 宽字符串以 NUL 结尾；输出指针由 Pidl 接管释放。
            let hr = unsafe {
                SHParseDisplayName(
                    parent_wide.as_ptr(),
                    ptr::null_mut(),
                    &raw mut parent_pidl,
                    0,
                    ptr::null_mut(),
                )
            };
            if hr < 0 || parent_pidl.is_null() {
                return Err(format!(
                    "SHParseDisplayName 失败（{}）：0x{:08X}",
                    first_parent.display(),
                    hr as u32
                ));
            }
            let parent = Pidl(parent_pidl);

            let mut children: Vec<Pidl> = Vec::with_capacity(paths.len());
            let mut child_ptrs: Vec<*const ITEMIDLIST> = Vec::with_capacity(paths.len());
            for path in paths {
                let wide = to_wide(path)?;
                let mut full: *mut ITEMIDLIST = ptr::null_mut();
                // SAFETY: 同上，输出由 Pidl 接管。
                let hr = unsafe {
                    SHParseDisplayName(
                        wide.as_ptr(),
                        ptr::null_mut(),
                        &raw mut full,
                        0,
                        ptr::null_mut(),
                    )
                };
                if hr < 0 || full.is_null() {
                    return Err(format!(
                        "SHParseDisplayName 失败（{}）：0x{:08X}",
                        path.display(),
                        hr as u32
                    ));
                }
                // 先用 Pidl 接管 full，即使 ILFindChild 失败也会由 Drop 释放。
                let full_pidl = Pidl(full);
                // SAFETY: ILFindChild 返回的子 PIDL 指向 full 内部，不单独拥有内存。
                let child = unsafe { ILFindChild(parent.0, full_pidl.0) };
                if child.is_null() {
                    return Err(format!("路径不在同一目录下：{}", path.display()));
                }
                children.push(full_pidl);
                child_ptrs.push(child);
            }

            let mut object: *mut c_void = ptr::null_mut();
            // SAFETY: apidl 指向的子 PIDL 由 children 保活；接口标识为 IID_IDataObject。
            let hr = unsafe {
                SHCreateDataObject(
                    parent.0,
                    child_ptrs.len() as UINT,
                    child_ptrs.as_ptr(),
                    ptr::null_mut(),
                    &IID_IDATAOBJECT,
                    &raw mut object,
                )
            };
            if hr < 0 || object.is_null() {
                return Err(format!("SHCreateDataObject 失败：0x{:08X}", hr as u32));
            }

            let data = DataObject {
                ptr: object.cast::<IDataObject>(),
            };

            Ok(Self {
                data,
                _parent: parent,
                _children: children,
                _ole: ole,
            })
        }

        /// 发起拖放。`Ok(true)` 表示已按复制放置，`Ok(false)` 表示取消或未复制。
        fn drag(&self) -> Result<bool, String> {
            let mut effect: DWORD = 0;
            // SAFETY: 数据对象在调用期间存活；无源窗口、无自定义放置源，只允许 COPY。
            let hr = unsafe {
                SHDoDragDrop(
                    ptr::null_mut(),
                    self.data.ptr,
                    ptr::null_mut(),
                    DROPEFFECT_COPY,
                    &raw mut effect,
                )
            };
            match hr {
                // 成功码包含 S_OK 与 DRAGDROP_S_DROP；仅在目标确认 COPY 时视为已放置。
                S_OK | DRAGDROP_S_DROP => Ok(effect & DROPEFFECT_COPY != 0),
                DRAGDROP_S_CANCEL => Ok(false),
                other => Err(format!("SHDoDragDrop 失败：0x{:08X}", other as u32)),
            }
        }
    }

    pub(crate) fn drag_files(paths: &[PathBuf]) -> Result<bool, String> {
        Prepared::build(paths)?.drag()
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::fs;

        fn normalized(path: &Path) -> String {
            fs::canonicalize(path)
                .unwrap_or_else(|_| path.to_path_buf())
                .to_string_lossy()
                .to_lowercase()
        }

        /// 无窗口、无交互：只构造外壳数据对象并通过 COM 读取 CF_HDROP。
        #[test]
        fn data_object_exposes_hdrop_for_chinese_paths() {
            let dir = tempfile::tempdir().expect("创建临时目录失败");
            let file_a = dir.path().join("测试文件一.txt");
            let file_b = dir.path().join("测试 文件二.dat");
            let sub_dir = dir.path().join("子目录 测试");
            fs::write(&file_a, b"a").expect("写入文件失败");
            fs::write(&file_b, b"b").expect("写入文件失败");
            fs::create_dir(&sub_dir).expect("创建子目录失败");
            fs::write(sub_dir.join("内部文件.txt"), b"c").expect("写入子文件失败");

            let prepared = Prepared::build(&[file_a.clone(), file_b.clone(), sub_dir.clone()])
                .expect("构造数据对象失败");
            let dropped = prepared.data.read_hdrop().expect("读取 CF_HDROP 失败");

            assert_eq!(dropped.len(), 3, "CF_HDROP 路径数量不符：{dropped:?}");
            let mut expected = [&file_a, &file_b, &sub_dir]
                .iter()
                .map(|p| normalized(p))
                .collect::<Vec<_>>();
            let mut actual = dropped.iter().map(|p| normalized(p)).collect::<Vec<_>>();
            expected.sort();
            actual.sort();
            assert_eq!(actual, expected, "CF_HDROP 返回路径与输入不一致");
        }

        #[test]
        fn single_directory_is_supported() {
            let dir = tempfile::tempdir().expect("创建临时目录失败");
            let sub_dir = dir.path().join("仅目录");
            fs::create_dir(&sub_dir).expect("创建子目录失败");

            let prepared =
                Prepared::build(std::slice::from_ref(&sub_dir)).expect("构造数据对象失败");
            let dropped = prepared.data.read_hdrop().expect("读取 CF_HDROP 失败");

            assert_eq!(dropped.len(), 1);
            assert_eq!(normalized(&dropped[0]), normalized(&sub_dir));
        }

        #[test]
        fn empty_input_is_rejected() {
            let err = Prepared::build(&[]).err().expect("空输入应当报错");
            assert!(err.contains("没有可拖出的路径"), "意外错误：{err}");
        }

        #[test]
        fn paths_in_different_directories_are_rejected() {
            let dir_a = tempfile::tempdir().expect("创建临时目录失败");
            let dir_b = tempfile::tempdir().expect("创建临时目录失败");
            let file_a = dir_a.path().join("甲.txt");
            let file_b = dir_b.path().join("乙.txt");
            fs::write(&file_a, b"a").expect("写入文件失败");
            fs::write(&file_b, b"b").expect("写入文件失败");

            let err = Prepared::build(&[file_a, file_b])
                .err()
                .expect("跨目录应当报错");
            assert!(err.contains("同一目录"), "意外错误：{err}");
        }

        #[test]
        fn missing_path_is_rejected() {
            let dir = tempfile::tempdir().expect("创建临时目录失败");
            let ghost = dir.path().join("不存在的文件.txt");

            let err = Prepared::build(&[ghost]).err().expect("不存在路径应当报错");
            assert!(err.contains("路径不存在"), "意外错误：{err}");
        }
    }
}

#[cfg(windows)]
pub(super) use imp::drag_files;

#[cfg(not(windows))]
pub(super) fn drag_files(_paths: &[std::path::PathBuf]) -> Result<bool, String> {
    Err("当前平台不支持原生文件拖出".to_string())
}
