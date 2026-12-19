# RustNess

Harness viết bằng Rust để chạy **nhiều AI agent** có khả năng:

- **tự phân việc**: agent gốc (orchestrator) chia nhiệm vụ thành các phần nhỏ;
- **gọi thêm agent** (`spawn_agent`): agent con làm việc độc lập, có vai trò và nhiệm vụ riêng;
- **thực hiện nhiệm vụ** trên máy ảo: mỗi agent được cấp **một máy ảo Arch Linux riêng** chạy trên máy chính (QEMU/KVM).

Dự án chỉ dùng thư viện chuẩn Rust (không có crate ngoài). Các công cụ hệ thống được gọi qua tiến trình con: `qemu-system-x86_64`, `qemu-img`, `ssh`, `ssh-keygen`, `curl`, và `genisoimage`/`xorriso`.

## Kiến trúc

```
                    rustness run --goal "..."
                              │
                 ┌────────────▼─────────────┐
                 │ Runtime (bộ điều phối)    │  đăng ký agent, hộp thư,
                 │  - giới hạn agent/độ sâu  │  giới hạn slot VM, gom kết quả
                 │  - slots VM               │
                 └──┬──────────┬────────────┘
        luồng riêng │          │ spawn_agent (con)
          ┌─────────▼──┐   ┌───▼────────┐
          │ a1 (root)  │──▶│ a2 (con)   │──▶ a4 (cháu) ...
          │ vòng lặp   │◀──│ vòng lặp   │
          │ LLM + tool │   │ LLM + tool │
          └─────┬──────┘   └─────┬──────┘
                │ VM riêng       │ VM riêng
          ┌─────▼──────┐   ┌─────▼──────┐
          │ QEMU/KVM   │   │ QEMU/KVM   │   overlay qcow2 trên image Arch gốc
          │ Arch Linux │   │ Arch Linux │   SSH (user: agent) + QMP
          └────────────┘   └────────────┘
```

### Các module

| File | Vai trò |
|------|---------|
| `src/main.rs` | Lệnh CLI: `run`, `init`, `check`, `clean`, `help` |
| `src/runtime.rs` | Bộ điều phối: đăng ký agent, hộp thư, `spawn`, `send`, `join_all`, gửi kết quả về cha |
| `src/agent.rs` | Vòng lặp agent: gọi LLM, thực thi công cụ, quản lý VM và slot, lược lịch sử |
| `src/vm.rs` | Máy ảo: overlay qcow2, seed cloud-init, boot QEMU, SSH, QMP (`stop`/`cont`/`quit`), `Slots` |
| `src/llm.rs` | Client API chat tương thích OpenAI (tool calling), gọi qua `curl` |
| `src/tools.rs` | Schema các công cụ gửi cho LLM |
| `src/config.rs` | Cấu hình từ biến môi trường `RUSTNESS_*` |
| `src/json.rs` | Đọc/ghi JSON tối giản |
| `src/log.rs` | Nhật ký sự kiện (JSON Lines) |
| `src/util.rs` | Chạy tiến trình có timeout, quoting shell, ghi file quyền 0600 |
| `scripts/prepare-arch-image.sh` | Tải image Arch Linux cloud chính thức làm image gốc |

### Công cụ mà mỗi agent có

| Công cụ | Tác dụng |
|---------|----------|
| `shell(command, timeout_secs)` | Chạy lệnh bash trên VM của agent (có sudo) |
| `read_file(path)` / `write_file(path, content)` | Đọc/ghi file trên VM |
| `spawn_agent(role, goal, context?)` | Tạo agent con với VM riêng; kết quả tự gửi về cha |
| `send_message(to, content)` | Gửi tin cho `parent` hoặc một agent khác |
| `wait_message(timeout_secs)` | Tạm dừng VM và chờ tin nhắn/kết quả |
| `list_agents()` | Liệt kê agent và trạng thái |
| `finish(result, success)` | Kết thúc và gửi kết quả cho cha (không được gọi khi con còn chạy) |

### Vòng đời và quản lý tài nguyên

1. **Lazy VM**: agent chưa dùng `shell`/`read_file`/`write_file` thì chưa có VM. Khi cần, harness tạo overlay qcow2, boot QEMU, và chờ SSH sẵn sàng.
2. **Tạm dừng khi không làm việc**: trước mỗi lượt gọi LLM và khi chờ tin nhắn, VM được **tạm dừng** (QMP `stop`). Vì vậy slot "VM đang chạy" chỉ bị giữ khi lệnh đang thực thi, và cha chờ con không gây deadlock.
3. **Hủy khi kết thúc**: khi agent xong (hoặc lỗi/panic), VM bị tắt và thư mục overlay bị xóa (trừ khi `RUSTNESS_KEEP_VMS=1`).
4. **Giới hạn**:
   - `RUSTNESS_MAX_AGENTS`: tổng số agent trong một lần chạy;
   - `RUSTNESS_MAX_DEPTH`: độ sâu cây agent (root = 0);
   - `RUSTNESS_MAX_RUNNING_VMS`: số VM đang chạy đồng thời (CPU);
   - `RUSTNESS_MAX_VMS`: tổng số VM tồn tại, kể cả đang tạm dừng (RAM);
   - `RUSTNESS_MAX_STEPS`: số bước LLM tối đa mỗi agent.

### Luồng tin nhắn

- Mỗi agent có một **hộp thư**. Trước mỗi lượt LLM, tin nhắn đến được đưa vào hội thoại dưới dạng `[kết quả từ a2]: ...`.
- Khi agent con gọi `finish`, harness tự gửi kết quả về cha (`kind = result`, hoặc `error` nếu thất bại).
- Khi LLM trả lời không có công cụ nhưng vẫn còn con đang chạy, agent tự chờ con thay vì kết thúc.

## Yêu cầu hệ thống

- Linux x86_64 có **KVM** (`/dev/kvm`) để chạy nhanh; không có KVM vẫn chạy được với TCG nhưng rất chậm.
- Rust stable (edition 2021).
- Gói hệ thống (ví dụ Debian/Ubuntu):

  ```bash
  sudo apt install qemu-system-x86 qemu-utils openssh-client genisoimage curl
  ```

  Trên Arch Linux: `sudo pacman -S qemu-full openssh cdrtools curl` (`cdrtools` cung cấp `mkisofs`).
- Khóa API của một nhà cung cấp LLM tương thích OpenAI.

## Cài đặt và chạy

```bash
# 1. Build
cargo build --release
export PATH="$PWD/target/release:$PATH"

# 2. Tạo thư mục làm việc và khóa SSH
rustness init

# 3. Tải image Arch Linux gốc (một lần)
RUSTNESS_DISK_SIZE=20G scripts/prepare-arch-image.sh

# 4. Cấu hình LLM
export RUSTNESS_LLM_MODEL=gpt-4o-mini
export RUSTNESS_LLM_API_KEY=sk-...          # hoặc OPENAI_API_KEY
# export RUSTNESS_LLM_URL=https://.../v1/chat/completions   # nhà cung cấp khác

# 5. Kiểm tra môi trường
rustness check

# 6. Chạy
rustness run --goal "Tạo một thư viện Rust nhỏ tính số Fibonacci, có test, và kiểm tra nó chạy đúng trên máy ảo"
rustness run --goal-file examples/goal.txt
```

Kết quả cuối cùng được in ra stdout; nhật ký chi tiết (JSON Lines) nằm trong `.rustness/logs/run-<thời gian>.jsonl`. Nhật ký in tóm tắt ra stderr theo từng agent.

Dọn dẹp VM còn sót lại sau khi bị ngắt (Ctrl+C không tự tắt QEMU vì QEMU chạy dạng daemon):

```bash
rustness clean
```

## Cấu hình (biến môi trường)

| Biến | Mặc định | Ý nghĩa |
|------|----------|---------|
| `RUSTNESS_HOME` | `./.rustness` | Thư mục làm việc (overlay, khóa, nhật ký) |
| `RUSTNESS_BASE_IMAGE` | `$RUSTNESS_HOME/images/archlinux-base.qcow2` | Image Arch gốc |
| `RUSTNESS_SSH_KEY` | `$RUSTNESS_HOME/ssh/id_ed25519` | Khóa SSH đăng nhập VM |
| `RUSTNESS_QEMU` / `RUSTNESS_QEMU_IMG` | `qemu-system-x86_64` / `qemu-img` | Đường dẫn công cụ QEMU |
| `RUSTNESS_FIRMWARE` | (trống) | `OVMF_CODE.fd` nếu image cần UEFI |
| `RUSTNESS_KVM` | tự phát hiện | `1`/`0` để bật/tắt KVM |
| `RUSTNESS_VM_MEM_MB` / `RUSTNESS_VM_CPUS` | `2048` / `2` | Tài nguyên mỗi VM |
| `RUSTNESS_SSH_BASE_PORT` | `22200` | Cổng SSH cục bộ đầu tiên (mỗi VM một cổng) |
| `RUSTNESS_VM_BOOT_TIMEOUT` | `300` | Thời gian chờ VM sẵn sàng (giây) |
| `RUSTNESS_KEEP_VMS` | `0` | `1` để giữ thư mục VM sau khi chạy |
| `RUSTNESS_MAX_AGENTS` | `10` | Tổng số agent |
| `RUSTNESS_MAX_DEPTH` | `3` | Độ sâu tối đa |
| `RUSTNESS_MAX_STEPS` | `30` | Số bước LLM tối đa mỗi agent |
| `RUSTNESS_MAX_RUNNING_VMS` | `2` | VM đang chạy đồng thời |
| `RUSTNESS_MAX_VMS` | `4` | Tổng VM tồn tại |
| `RUSTNESS_LLM_URL` | OpenAI chat completions | Endpoint tương thích OpenAI |
| `RUSTNESS_LLM_MODEL` | (bắt buộc) | Tên mô hình |
| `RUSTNESS_LLM_API_KEY` / `OPENAI_API_KEY` | (bắt buộc) | Khóa API |
| `RUSTNESS_LLM_TIMEOUT` | `300` | Thời gian chờ mỗi lượt LLM (giây) |

## Bảo mật

- Mỗi VM là một overlay riêng; image gốc không bị ghi đè. VM chạy trong QEMU với mạng user-mode, chỉ mở cổng SSH trên `127.0.0.1`.
- Khóa API được đưa cho `curl` qua file cấu hình tạm quyền `0600` (không xuất hiện trong `ps`) và file này bị xóa ngay sau mỗi lượt gọi.
- Lệnh shell do LLM sinh ra chạy **bên trong VM**, không chạy trên máy chủ. Tuy nhiên VM có sudo không cần mật khẩu, và mạng user-mode của QEMU cho phép truy cập Internet ra ngoài. Đừng đưa vào các nhiệm vụ có dữ liệu nhạy cảm.
- Cấu hình SSH của VM dùng `StrictHostKeyChecking=no` và `UserKnownHostsFile=/dev/null` vì mỗi VM là khách mới trên `127.0.0.1` với các cổng khác nhau.

## Hạn chế đã biết

- Trạng thái chỉ nằm trong bộ nhớ: nếu harness bị dừng, các agent đang chạy không được khôi phục (nhật ký vẫn còn để xem).
- Dừng bằng Ctrl+C không tự tắt VM; hãy chạy `rustness clean`.
- Image Arch mặc định dùng cloud-init. Nếu image của bạn cần UEFI, đặt `RUSTNESS_FIRMWARE`.
- Chưa có cơ chế giới hạn chi phí LLM theo token.

## Kiểm thử

```bash
cargo test          # kiểm thử bộ JSON
cargo clippy        # nếu đã cài clippy
```
