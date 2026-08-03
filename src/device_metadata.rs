//! Windows 物理设备元数据解析。
//!
//! WGI/XInput 看到的可能是厂商提供的 Xbox 兼容子设备（常见为 045E:02FF），
//! 品牌和型号则保留在它的 USB/蓝牙父设备节点。这里通过 Configuration Manager
//! 沿 PnP 父链读取总线报告名称，避免把兼容接口名称当成物理型号。

use log::{debug, warn};
use std::collections::HashMap;
use std::ptr::{null, null_mut};
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_DevNode_PropertyW, CM_Get_Device_IDW, CM_Get_Device_ID_ListW,
    CM_Get_Device_ID_List_SizeW, CM_Get_Device_ID_Size, CM_Get_Parent, CM_Locate_DevNodeW,
    CM_GETIDLIST_FILTER_PRESENT, CM_LOCATE_DEVNODE_NORMAL, CR_BUFFER_SMALL, CR_SUCCESS,
};
use windows_sys::Win32::Devices::Properties::{
    DEVPKEY_Device_BusReportedDeviceDesc, DEVPKEY_Device_ContainerId, DEVPROP_TYPE_GUID,
    DEVPROP_TYPE_STRING,
};
use windows_sys::Win32::Foundation::DEVPROPKEY;

const MAX_PARENT_DEPTH: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PhysicalDeviceMetadata {
    pub display_name: String,
    pub vendor_id: Option<u16>,
    pub product_id: Option<u16>,
    pub container_id: Option<[u8; 16]>,
    pub instance_id: String,
}

/// 根据 WGI 暴露的接口 VID/PID 查找唯一的物理设备身份。
///
/// 多个兼容接口对应不同物理型号时返回 None，宁可让上层降级，也不误标设备。
pub(crate) fn resolve_physical_device(
    interface_vendor_id: u16,
    interface_product_id: u16,
) -> Option<PhysicalDeviceMetadata> {
    if interface_vendor_id == 0 || interface_product_id == 0 {
        return None;
    }
    let needle = format!("VID_{interface_vendor_id:04X}&PID_{interface_product_id:04X}");
    let mut candidates = enumerate_present_device_ids()
        .into_iter()
        .filter(|id| id.to_ascii_uppercase().contains(&needle))
        .filter_map(|id| physical_ancestor(&id))
        .collect::<Vec<_>>();

    if candidates.is_empty() {
        return None;
    }

    // HID、USB 和 XInput 子节点经常指向同一个容器，先按容器去重。
    let mut by_identity = HashMap::<String, PhysicalDeviceMetadata>::new();
    for candidate in candidates.drain(..) {
        let key = candidate
            .container_id
            .map(|id| format!("container:{id:02x?}"))
            .unwrap_or_else(|| {
                format!(
                    "{}:{:04x}:{:04x}",
                    candidate.display_name.to_ascii_lowercase(),
                    candidate.vendor_id.unwrap_or_default(),
                    candidate.product_id.unwrap_or_default()
                )
            });
        by_identity.entry(key).or_insert(candidate);
    }

    let mut unique = by_identity.into_values().collect::<Vec<_>>();
    if unique.len() == 1 {
        return unique.pop();
    }

    // 多台同型号手柄即使无法一一映射，显示型号仍然不会出错。
    let first = &unique[0];
    let same_model = unique.iter().all(|candidate| {
        candidate
            .display_name
            .eq_ignore_ascii_case(&first.display_name)
            && candidate.vendor_id == first.vendor_id
            && candidate.product_id == first.product_id
    });
    if same_model {
        return unique.into_iter().next();
    }

    warn!(
        "PnP 元数据匹配到多个不同物理设备，放弃推断: interface={:04x}:{:04x} candidates={:?}",
        interface_vendor_id, interface_product_id, unique
    );
    None
}

fn physical_ancestor(instance_id: &str) -> Option<PhysicalDeviceMetadata> {
    let wide = to_wide(instance_id);
    let mut devinst = 0;
    let result =
        unsafe { CM_Locate_DevNodeW(&mut devinst, wide.as_ptr(), CM_LOCATE_DEVNODE_NORMAL) };
    if result != CR_SUCCESS {
        return None;
    }

    let container_id = devnode_property_bytes(devinst, &DEVPKEY_Device_ContainerId).and_then(
        |(property_type, bytes)| {
            (property_type == DEVPROP_TYPE_GUID && bytes.len() >= 16)
                .then(|| bytes[..16].try_into().expect("GUID 长度已经检查"))
        },
    );

    let mut current = devinst;
    for _ in 0..MAX_PARENT_DEPTH {
        if let Some(display_name) =
            devnode_string_property(current, &DEVPKEY_Device_BusReportedDeviceDesc)
        {
            let physical_instance_id = devnode_id(current).unwrap_or_default();
            let (vendor_id, product_id) = parse_vid_pid(&physical_instance_id)
                .map(|(vendor, product)| (Some(vendor), Some(product)))
                .unwrap_or((None, None));
            debug!(
                "PnP 物理设备解析: interface={} physical={} name={}",
                instance_id, physical_instance_id, display_name
            );
            return Some(PhysicalDeviceMetadata {
                display_name,
                vendor_id,
                product_id,
                container_id,
                instance_id: physical_instance_id,
            });
        }

        let mut parent = 0;
        if unsafe { CM_Get_Parent(&mut parent, current, 0) } != CR_SUCCESS {
            break;
        }
        current = parent;
    }
    None
}

fn enumerate_present_device_ids() -> Vec<String> {
    let mut length = 0;
    let result =
        unsafe { CM_Get_Device_ID_List_SizeW(&mut length, null(), CM_GETIDLIST_FILTER_PRESENT) };
    if result != CR_SUCCESS || length < 2 {
        return Vec::new();
    }

    let mut buffer = vec![0u16; length as usize];
    let result = unsafe {
        CM_Get_Device_ID_ListW(
            null(),
            buffer.as_mut_ptr(),
            buffer.len() as u32,
            CM_GETIDLIST_FILTER_PRESENT,
        )
    };
    if result != CR_SUCCESS {
        return Vec::new();
    }

    buffer
        .split(|value| *value == 0)
        .take_while(|part| !part.is_empty())
        .map(String::from_utf16_lossy)
        .collect()
}

fn devnode_id(devinst: u32) -> Option<String> {
    let mut length = 0;
    if unsafe { CM_Get_Device_ID_Size(&mut length, devinst, 0) } != CR_SUCCESS {
        return None;
    }
    let mut buffer = vec![0u16; length as usize + 1];
    if unsafe { CM_Get_Device_IDW(devinst, buffer.as_mut_ptr(), buffer.len() as u32, 0) }
        != CR_SUCCESS
    {
        return None;
    }
    let end = buffer
        .iter()
        .position(|value| *value == 0)
        .unwrap_or(buffer.len());
    Some(String::from_utf16_lossy(&buffer[..end]))
}

fn devnode_string_property(devinst: u32, key: &DEVPROPKEY) -> Option<String> {
    let (property_type, bytes) = devnode_property_bytes(devinst, key)?;
    if property_type != DEVPROP_TYPE_STRING {
        return None;
    }
    let wide = bytes
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .take_while(|value| *value != 0)
        .collect::<Vec<_>>();
    let value = String::from_utf16_lossy(&wide).trim().to_string();
    (!value.is_empty()).then_some(value)
}

fn devnode_property_bytes(devinst: u32, key: &DEVPROPKEY) -> Option<(u32, Vec<u8>)> {
    let mut property_type = 0;
    let mut size = 0;
    let result = unsafe {
        CM_Get_DevNode_PropertyW(devinst, key, &mut property_type, null_mut(), &mut size, 0)
    };
    if result != CR_BUFFER_SMALL || size == 0 {
        return None;
    }

    let mut buffer = vec![0u8; size as usize];
    let result = unsafe {
        CM_Get_DevNode_PropertyW(
            devinst,
            key,
            &mut property_type,
            buffer.as_mut_ptr(),
            &mut size,
            0,
        )
    };
    if result != CR_SUCCESS {
        return None;
    }
    buffer.truncate(size as usize);
    Some((property_type, buffer))
}

fn parse_vid_pid(value: &str) -> Option<(u16, u16)> {
    let upper = value.to_ascii_uppercase();
    let vendor = parse_hex_after(&upper, "VID_")?;
    let product = parse_hex_after(&upper, "PID_")?;
    Some((vendor, product))
}

fn parse_hex_after(value: &str, marker: &str) -> Option<u16> {
    let start = value.find(marker)? + marker.len();
    let digits = value.get(start..start + 4)?;
    u16::from_str_radix(digits, 16).ok()
}

fn to_wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::parse_vid_pid;

    #[test]
    fn parses_vid_pid_from_usb_and_hid_ids() {
        assert_eq!(
            parse_vid_pid("USB\\VID_3537&PID_1004&REV_0147"),
            Some((0x3537, 0x1004))
        );
        assert_eq!(
            parse_vid_pid("HID\\VID_045E&PID_02FF&IG_00"),
            Some((0x045e, 0x02ff))
        );
        assert_eq!(parse_vid_pid("USB\\ROOT_HUB30"), None);
    }
}
