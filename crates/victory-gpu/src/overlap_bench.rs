//! Whether the host card runs a COMPUTE queue's work beside a DIRECT queue's, and how much of it:
//! a compute load and a drawing load of ours, each alone, both on the one DIRECT queue (as the
//! host runs everything now), and the compute load on a COMPUTE queue of its own beside the
//! drawing. What is saved against "both on the one queue" is the overlap.
//!
//! Two shapes of each load, since what fits beside what depends on how full the card's shader
//! units are: compute "wide" (many threads, short) and "narrow" (few threads that run long);
//! drawing "full" (one triangle over the whole target, a long pixel shader) and "small" (thousands
//! of small triangles). The loads are sized on the card itself, to about [`COMPUTE_MS`] and
//! [`DRAW_MS`] alone.
//!
//! Ignored by default; run it with
//! `cargo test -p victory-gpu --release --lib overlap_bench -- --ignored --nocapture`.
//! It needs no title files.

use windows::Win32::Foundation::{HANDLE, RECT};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
use windows::core::{Interface, PCSTR, s};

const COMPUTE_MS: f64 = 5.0;
const DRAW_MS: f64 = 10.0;
const RUNS: usize = 15;
const WIDTH: u32 = 1280;
const HEIGHT: u32 = 720;
/// Small triangles a frame of the "small" drawing load.
const SMALL_DRAWS: u32 = 3000;

const SHADERS: &str = r#"
#define RSC "RootConstants(num32BitConstants=1, b0), UAV(u0)"
#define RSG "RootConstants(num32BitConstants=2, b0)"
cbuffer C : register(b0) { uint iters; uint small; };
RWStructuredBuffer<uint> out0 : register(u0);
uint spin(uint x, uint n) {
    [loop] for (uint i = 0; i < n; i++) { x = x * 1664525u + 1013904223u; }
    return x;
}
[RootSignature(RSC)] [numthreads(64, 1, 1)]
void wide(uint3 id : SV_DispatchThreadID) { out0[id.x & 0xffff] = spin(id.x, iters); }
[RootSignature(RSC)] [numthreads(8, 8, 1)]
void narrow(uint3 id : SV_DispatchThreadID) { out0[(id.x + id.y * 80) & 0xffff] = spin(id.x + id.y, iters); }
[RootSignature(RSG)]
float4 vs(uint v : SV_VertexID, uint i : SV_InstanceID) : SV_Position {
    float2 p = float2((v & 1) ? 1.0 : 0.0, (v & 2) ? 1.0 : 0.0);
    if (small != 0) {
        float2 at = float2((i % 60) / 60.0, (i / 60) / 50.0) * 2 - 1;
        return float4(at + p * 0.03, 0.5, 1);
    }
    return float4(p * 4 - 1, 0.5, 1);
}
float4 ps(float4 at : SV_Position) : SV_Target {
    uint x = spin((uint)at.x + (uint)at.y * 4096u, iters);
    return float4((x & 255) / 255.0, 0.5, 0.25, 1);
}
"#;

fn compile(entry: &str, target: &str) -> Vec<u8> {
    let entry = std::ffi::CString::new(entry).unwrap();
    let target = std::ffi::CString::new(target).unwrap();
    let mut code: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    // SAFETY: the source and names outlive the call.
    unsafe {
        let made = D3DCompile(
            SHADERS.as_ptr().cast(),
            SHADERS.len(),
            s!("overlap"),
            None,
            None,
            PCSTR(entry.as_ptr().cast()),
            PCSTR(target.as_ptr().cast()),
            0,
            0,
            &mut code,
            Some(&mut errors),
        );
        if let Err(e) = made {
            let said = errors
                .map(|b| String::from_utf8_lossy(std::slice::from_raw_parts(b.GetBufferPointer().cast::<u8>(), b.GetBufferSize())).into_owned())
                .unwrap_or_default();
            panic!("{e}: {said}");
        }
        let code = code.unwrap();
        std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize()).to_vec()
    }
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

/// One queue with a list, its allocator and a fence of its own.
struct Line {
    queue: ID3D12CommandQueue,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    fence: ID3D12Fence,
    event: HANDLE,
    sent: u64,
}

impl Line {
    /// # Safety
    /// A live device.
    unsafe fn new(device: &ID3D12Device, kind: D3D12_COMMAND_LIST_TYPE) -> Line {
        // SAFETY: plain object creation.
        unsafe {
            let queue: ID3D12CommandQueue =
                device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: kind, ..Default::default() }).unwrap();
            let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(kind).unwrap();
            let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, kind, &allocator, None).unwrap();
            list.Close().unwrap();
            Line {
                queue,
                allocator,
                list,
                fence: device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap(),
                event: CreateEventW(None, false, false, None).unwrap(),
                sent: 0,
            }
        }
    }

    /// # Safety
    /// Nothing of this line is on the card.
    unsafe fn begin(&self) {
        // SAFETY: the caller's.
        unsafe {
            self.allocator.Reset().unwrap();
            self.list.Reset(&self.allocator, None).unwrap();
        }
    }

    /// # Safety
    /// A recorded, open list.
    unsafe fn send(&mut self) {
        // SAFETY: the caller's.
        unsafe {
            self.list.Close().unwrap();
            self.queue.ExecuteCommandLists(&[Some(self.list.cast::<ID3D12CommandList>().unwrap())]);
            self.sent += 1;
            self.queue.Signal(&self.fence, self.sent).unwrap();
        }
    }

    /// # Safety
    /// As `send`.
    unsafe fn wait(&self) {
        // SAFETY: our fence and event.
        unsafe {
            if self.fence.GetCompletedValue() < self.sent {
                self.fence.SetEventOnCompletion(self.sent, self.event).unwrap();
                WaitForSingleObject(self.event, INFINITE);
            }
        }
    }
}

#[test]
#[ignore = "benchmark; see the module notes"]
fn bench_compute_queue_beside_direct() {
    let Some(host) = crate::host::host() else {
        eprintln!("no host GPU");
        return;
    };
    let device = &host.device;
    // SAFETY: plain D3D12 object creation with valid descriptions; the objects outlive every
    // list recorded and run below, and each list is reset only after its queue's fence passed.
    unsafe {
        let mut direct = Line::new(device, D3D12_COMMAND_LIST_TYPE_DIRECT);
        let mut compute = Line::new(device, D3D12_COMMAND_LIST_TYPE_COMPUTE);

        let buffer = || {
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: 65536 * 4,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: DXGI_FORMAT_UNKNOWN,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                ..Default::default()
            };
            let mut made: Option<ID3D12Resource> = None;
            device
                .CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    None,
                    &mut made,
                )
                .unwrap();
            made.unwrap()
        };
        let out = buffer();
        let out_at = out.GetGPUVirtualAddress();

        let (wide, narrow) = (compile("wide", "cs_5_1"), compile("narrow", "cs_5_1"));
        let compute_root: ID3D12RootSignature = device.CreateRootSignature(0, &wide).unwrap();
        let compute_pso = |code: &[u8]| -> ID3D12PipelineState {
            device
                .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&compute_root),
                    CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
                    ..Default::default()
                })
                .unwrap()
        };
        let (wide_pso, narrow_pso) = (compute_pso(&wide), compute_pso(&narrow));

        let (vs, ps) = (compile("vs", "vs_5_1"), compile("ps", "ps_5_1"));
        let draw_root: ID3D12RootSignature = device.CreateRootSignature(0, &vs).unwrap();
        let mut desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::transmute_copy(&draw_root),
            VS: D3D12_SHADER_BYTECODE { pShaderBytecode: vs.as_ptr().cast(), BytecodeLength: vs.len() },
            PS: D3D12_SHADER_BYTECODE { pShaderBytecode: ps.as_ptr().cast(), BytecodeLength: ps.len() },
            SampleMask: u32::MAX,
            RasterizerState: D3D12_RASTERIZER_DESC {
                FillMode: D3D12_FILL_MODE_SOLID,
                CullMode: D3D12_CULL_MODE_NONE,
                DepthClipEnable: true.into(),
                ..Default::default()
            },
            PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
            NumRenderTargets: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        desc.BlendState.RenderTarget[0].RenderTargetWriteMask = D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8;
        desc.RTVFormats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
        let draw_pso: ID3D12PipelineState = device.CreateGraphicsPipelineState(&desc).unwrap();
        let mut target: Option<ID3D12Resource> = None;
        device
            .CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                D3D12_HEAP_FLAG_NONE,
                &D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                    Width: u64::from(WIDTH),
                    Height: HEIGHT,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                    ..Default::default()
                },
                D3D12_RESOURCE_STATE_RENDER_TARGET,
                None,
                &mut target,
            )
            .unwrap();
        let target = target.unwrap();
        let rtvs: ID3D12DescriptorHeap = device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                NumDescriptors: 1,
                ..Default::default()
            })
            .unwrap();
        let rtv = rtvs.GetCPUDescriptorHandleForHeapStart();
        device.CreateRenderTargetView(&target, None, rtv);

        // Compute: `narrow` is 10x8 groups of 64 (as few threads as the title's long passes
        // have), `wide` 4096 groups of 64.
        let record_compute = |list: &ID3D12GraphicsCommandList, narrow: bool, iters: u32| {
            list.SetComputeRootSignature(&compute_root);
            list.SetPipelineState(if narrow { &narrow_pso } else { &wide_pso });
            list.SetComputeRoot32BitConstant(0, iters, 0);
            list.SetComputeRootUnorderedAccessView(1, out_at);
            if narrow {
                list.Dispatch(10, 8, 1);
            } else {
                list.Dispatch(4096, 1, 1);
            }
        };
        let record_draw = |list: &ID3D12GraphicsCommandList, small: bool, iters: u32| {
            list.OMSetRenderTargets(1, Some(&rtv), false, None);
            list.RSSetViewports(&[D3D12_VIEWPORT {
                Width: WIDTH as f32,
                Height: HEIGHT as f32,
                MaxDepth: 1.0,
                ..Default::default()
            }]);
            list.RSSetScissorRects(&[RECT { left: 0, top: 0, right: WIDTH as i32, bottom: HEIGHT as i32 }]);
            list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            list.SetGraphicsRootSignature(&draw_root);
            list.SetPipelineState(&draw_pso);
            list.SetGraphicsRoot32BitConstant(0, iters, 0);
            list.SetGraphicsRoot32BitConstant(0, u32::from(small), 1);
            if small {
                for i in 0..SMALL_DRAWS {
                    list.DrawInstanced(3, 1, 0, i);
                }
            } else {
                list.DrawInstanced(3, 1, 0, 0);
            }
        };

        // (which loads, where the compute load goes) -> wall ms from the sends to both fences.
        #[derive(Clone, Copy, PartialEq)]
        enum Where {
            None,
            Direct,
            Compute,
        }
        let mut run = |draw: Option<(bool, u32)>, comp: Option<(bool, u32)>, at: Where| -> f64 {
            direct.begin();
            if let Some((small, iters)) = draw {
                record_draw(&direct.list, small, iters);
            }
            if let (Some((narrow, iters)), Where::Direct) = (comp, at) {
                record_compute(&direct.list, narrow, iters);
            }
            let beside = at == Where::Compute;
            if beside {
                compute.begin();
                let (narrow, iters) = comp.unwrap();
                record_compute(&compute.list, narrow, iters);
            }
            let began = std::time::Instant::now();
            direct.send();
            if beside {
                compute.send();
            }
            direct.wait();
            if beside {
                compute.wait();
            }
            began.elapsed().as_secs_f64() * 1e3
        };

        // The loads sized on this card: the loop counts that give the times asked for, alone.
        let mut sized = |draw: Option<bool>, comp: Option<bool>, want: f64| -> u32 {
            let mut iters = 64u32;
            for _ in 0..12 {
                let took = median(
                    (0..5)
                        .map(|_| match (draw, comp) {
                            (Some(small), _) => run(Some((small, iters)), None, Where::None),
                            (_, Some(narrow)) => run(None, Some((narrow, iters)), Where::Direct),
                            _ => unreachable!(),
                        })
                        .collect(),
                );
                if (took / want - 1.0).abs() < 0.05 {
                    break;
                }
                // (The time has a fixed part: move most of the way, not all.)
                let next = f64::from(iters) * (want / took.max(0.01)).clamp(0.25, 8.0);
                iters = (next as u32).clamp(1, 50_000_000);
            }
            iters
        };
        let draws = [("full", sized(Some(false), None, DRAW_MS)), ("small", sized(Some(true), None, DRAW_MS))];
        let computes = [("wide", sized(None, Some(false), COMPUTE_MS)), ("narrow", sized(None, Some(true), COMPUTE_MS))];

        let adapter = crate::host::adapter_name();
        println!("compute queue beside the direct queue on {adapter}: wall ms, median of {RUNS}");
        println!("loop counts: drawing full {}, small {} ({SMALL_DRAWS} triangles); compute wide {}, narrow {}", draws[0].1, draws[1].1, computes[0].1, computes[1].1);
        println!("drawing | compute | drawing alone | compute alone (direct) | compute alone (compute queue) | both on direct | compute beside | saved | of the compute's time");
        for (d, (draw_name, draw_iters)) in draws.iter().enumerate() {
            for (c, (comp_name, comp_iters)) in computes.iter().enumerate() {
                let (draw, comp) = (Some((d == 1, *draw_iters)), Some((c == 1, *comp_iters)));
                let mut t: [Vec<f64>; 5] = Default::default();
                for _ in 0..RUNS {
                    t[0].push(run(draw, None, Where::None));
                    t[1].push(run(None, comp, Where::Direct));
                    t[2].push(run(None, comp, Where::Compute));
                    t[3].push(run(draw, comp, Where::Direct));
                    t[4].push(run(draw, comp, Where::Compute));
                }
                let [alone_d, alone_c, alone_cq, both, beside] = t.map(median);
                let saved = both - beside;
                println!(
                    "{draw_name:>5} | {comp_name:>6} | {alone_d:6.2} | {alone_c:6.2} | {alone_cq:6.2} | {both:6.2} | {beside:6.2} | {saved:5.2} | {:3.0} %",
                    saved / alone_c * 100.0
                );
            }
        }
    }
}
