
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D12::*;

#[test]
fn gpu_upload_heaps_supported() {
    unsafe {
        let mut dev: Option<ID3D12Device> = None;
        if D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut dev).is_err() {
            println!("skipped: no device");
            return;
        }
        let dev = dev.unwrap();
        let mut o16 = D3D12_FEATURE_DATA_D3D12_OPTIONS16::default();
        let r = dev.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS16, &mut o16 as *mut _ as *mut _, std::mem::size_of_val(&o16) as u32);
        println!("OPTIONS16 query: {r:?}; GPUUploadHeapSupported = {}", o16.GPUUploadHeapSupported.as_bool());
        let mut arch = D3D12_FEATURE_DATA_ARCHITECTURE1::default();
        let r2 = dev.CheckFeatureSupport(D3D12_FEATURE_ARCHITECTURE1, &mut arch as *mut _ as *mut _, std::mem::size_of_val(&arch) as u32);
        println!("ARCHITECTURE1 query: {r2:?}; UMA = {}, CacheCoherentUMA = {}, IsolatedMMU = {}", arch.UMA.as_bool(), arch.CacheCoherentUMA.as_bool(), arch.IsolatedMMU.as_bool());
    }
}
