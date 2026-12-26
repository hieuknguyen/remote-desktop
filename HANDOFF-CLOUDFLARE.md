# Bàn giao Rust KVM cho AI agent tiếp theo

Ngày 16/12/2026 · Windows x64 · Thư mục `C:\remote-desktop`

**Đã dừng triển khai theo yêu cầu người dùng.** Bản Cloudflare chưa chạy được. Bản phát hành trong `dist` vẫn dùng TURN. Đọc mục 2 trước khi build hoặc dọn thư mục.

## 1. Yêu cầu đã thống nhất

Người dùng muốn bỏ việc thuê và vận hành VPS riêng cho Rust KVM. Hai máy dùng chung **một file `rust-kvm.exe`**. Người dùng cuối không phải mở cổng, cấu hình router, cài Cloudflare thủ công hay nhập lệnh.

1. **Máy được điều khiển** mở app, chọn màn hình và nhấn **Bắt đầu chia sẻ**. App khởi chạy Cloudflare Quick Tunnel, tạo link HTTPS tạm thời và mật khẩu ngẫu nhiên. Hiển thị hai giá trị riêng, mỗi giá trị có nút sao chép. Người dùng tự gửi cho người điều khiển.
2. **Máy điều khiển** mở cùng EXE, dán link và mật khẩu vào hai ô rồi nhấn **Bắt đầu điều khiển**. Máy này không khởi chạy `cloudflared`. Việc mở ứng dụng đơn thuần không được tự bật chia sẻ.
3. Chỉ cho phép một máy điều khiển đã xác thực. Máy chia sẻ phải thấy trạng thái phiên và có cách dừng ngay cả khi đang kết nối. Khi dừng chia sẻ hoặc thoát app, đóng phiên và tunnel. Lần chia sẻ mới tạo link và mật khẩu mới.
4. Giữ giao diện tiếng Việt hai cột, WGC, H.264 phần cứng, tùy chọn CPU, mục tiêu Full HD 60 FPS, co giãn đúng tỷ lệ, F11, kéo chọn chữ, chuột, bàn phím, Ctrl+C/V và đồng bộ clipboard văn bản. Giữ mã hóa đầu cuối và cơ chế phát hiện mất kết nối.

**Giới hạn cần nói rõ với người dùng.** Cloudflare vẫn chuyển tiếp toàn bộ lưu lượng. Đây là mô hình client/server ở tầng ứng dụng, không phải UDP ngang hàng. Quick Tunnel cấp hostname ngẫu nhiên, dành cho thử nghiệm và không cam kết thời gian hoạt động. Chưa có số liệu độ trễ hay FPS cho bản mới. Không tự chuyển sang dịch vụ trả phí.

## 2. Trạng thái thực tế khi bàn giao

| Thành phần | Trạng thái |
| --- | --- |
| `dist/rust-kvm.exe` | Bản TURN trước khi sửa, chưa bị ghi đè. SHA-256 `73D4DED7987575B3CBE37BE05263C09F2640C4735B5ADE68D9112BFA42DF34A7`. |
| `dist/rust-kvm-backend-ubuntu-24.04-x86_64.tar.gz` | Gói dịch vụ cũ còn nguyên. Chưa thay đổi hay tắt VPS, coturn hoặc dịch vụ signaling. |
| `src/`, `README.md` | Chưa sửa trong đợt chuyển sang Cloudflare. Vẫn mô tả và chạy theo kiến trúc TURN cũ. |
| `Cargo.toml` | Đã bỏ `webrtc = "0.21.0"` và `async-trait = "0.1"`. Đã thêm `tokio-tungstenite` 0.28 với native-tls, `futures-util` với sink, `tempfile`, các tính năng Windows JobObjects, Threading, Security và build-dependency `sha2` 0.10. Chưa có `build.rs`. |
| `Cargo.lock` | Cargo đã cập nhật khi build thử. `sha2` được thêm vào manifest sau lần build đó. Đồng bộ lại lockfile trước khi kiểm tra với `--locked`. |
| `target/tools/cloudflared.bin` | Tệp EXE Windows amd64 nguyên gốc, đổi đuôi khi tải. Đã đối chiếu SHA-256 với bản phát hành GitHub. Chưa nhúng, chưa chạy. |
| `licenses/cloudflared.txt` | Bản Apache License 2.0 của cloudflared. Bản tải ban đầu ở `target/tools/LICENSE`. |

**Build thử đã thất bại** với lỗi Rust E0433. Xem `target/build.log`. Tại `src/rtc_transport.rs:12` và `:85`, mã vẫn dùng `webrtc` và `async_trait` trong khi manifest đã bỏ hai dependency. Đây là lỗi chuyển đổi dở dang, chưa phải lỗi của Cloudflare. Chưa chạy thử tunnel, WebSocket hay hai máy.

Thư mục dự án chưa có Git. Sao lưu các tệp cần sửa trước khi tiếp tục. Nếu cần khôi phục mốc biên dịch cũ để đối chiếu, có thể tạm thêm lại hai dependency trên vào nhóm Windows và đồng bộ lockfile. Bản TURN cần biến môi trường `RUST_KVM_TURN_PASSWORD` để kết nối. Bản Cloudflare không cần biến này. Không ghi bí mật vào mã nguồn, log hay tài liệu.

**Không chạy `cargo clean` trước khi bảo toàn helper hoặc có bước tải lại.** Thư mục `target/` bị bỏ qua và có thể bị xóa. [Bản phát hành cloudflared 2026.12.2](https://github.com/cloudflare/cloudflared/releases/tag/2026.12.2) có [binary Windows amd64](https://github.com/cloudflare/cloudflared/releases/download/2026.12.2/cloudflared-windows-amd64.exe) với SHA-256 `6957105ACAF646BD45A85F651057BDE93738A7124DC41D6324F8ABFE530A7264`.

## 3. Kế hoạch kỹ thuật đề xuất, chưa triển khai

```text
Máy điều khiển                     Cloudflare                     Máy chia sẻ
Rust KVM ── WSS video + input ──► mạng Cloudflare ◄── tunnel ── cloudflared
                                                                   │
                                                       127.0.0.1:<cổng động>
                                                                   │
                                                          Rust KVM host
```

### A. Đóng gói và quản lý tunnel

- Thêm bước chuẩn bị có thể lặp lại trên máy build sạch. Ghim phiên bản, kiểm tra SHA-256 trước khi nhúng helper, kèm giấy phép có thể đọc được. Chỉ áp dụng cho bản Windows. Không phụ thuộc vĩnh viễn vào tệp trong `target/tools`.
- Khi người dùng bật chia sẻ, mở listener trên `127.0.0.1:0`, lấy cổng đã cấp, giải nén helper vào thư mục tạm riêng và chạy bằng đường dẫn tuyệt đối. Truyền từng đối số, tương đương `cloudflared tunnel --url http://127.0.0.1:<port>`. Không đăng ký Windows service hoặc tự chạy cùng hệ thống.
- Đọc liên tục stdout và stderr, nhận diện chính xác URL HTTPS có một nhãn con của `trycloudflare.com`. Đặt thời hạn khởi động, thông báo lỗi tiếng Việt nếu tiến trình thoát, thiếu mạng hoặc hết hạn chờ. Theo dõi tiến trình cả sau khi có URL. Không hiển thị link cũ nếu tunnel chết.
- Gắn vòng đời helper với phiên chia sẻ. Đề xuất Windows Job Object với `KILL_ON_JOB_CLOSE` và dọn tiến trình, tệp tạm khi dừng. Chỉ kết thúc tiến trình do phiên này tạo. Không đụng tới tunnel khác của người dùng.

### B. Thay lớp truyền dữ liệu

- `src/lib.rs` đang khai báo `rtc_transport`. Tạo module WebSocket và chuyển các điểm gọi trong `src/host.rs` và `src/viewer.rs` trước khi bỏ module cũ khỏi bản Windows. Không cần sửa hoặc triển khai lại backend Ubuntu để chạy chế độ mới.
- Máy điều khiển chuẩn hóa link HTTPS, chỉ cho phép hostname Quick Tunnel hợp lệ, từ chối userinfo, cổng tùy ý, query, fragment hoặc đường dẫn lạ. Dùng WSS với kiểm tra chứng thư mặc định. Không đưa mật khẩu vào URL.
- Hai kết nối WebSocket nhị phân cho video và input. Có thể dùng `tokio::io::duplex` làm cầu nối để giữ giao diện đọc/ghi hiện có. Giới hạn bộ đệm, kích thước bản tin, số kết nối chờ và thời gian bắt tay. Đóng cả hai kênh khi một kênh lỗi. Ghép đúng hai kênh của cùng một lần kết nối bằng mã phiên được xác thực. Không ghép hai socket chỉ dựa vào thứ tự đến.
- `src/pairing.rs` đang dùng mã phòng làm salt Argon2. Thay bằng hostname chuẩn hóa hoặc một định danh phiên thống nhất ở cả hai phía. Giữ mật khẩu ngẫu nhiên mạnh và Noise PSK trong `src/transport.rs`. Chỉ bắt đầu gửi ảnh, đồng bộ clipboard và nhận thao tác sau khi cả hai kênh xác thực thành công. Giới hạn thử sai và không ghi mật khẩu vào log.
- Giữ heartbeat 5 giây, timeout 20 giây và tối đa 3 lần thử kết nối lại khi phiên đã hoạt động bị ngắt. Nếu tunnel đã đổi URL thì yêu cầu link mới. Không thử vô hạn khi sai mật khẩu hay người dùng chủ động dừng.

### C. Giao diện và phát hành

- `src/bin/launcher.rs` hiện gọi `app.start_sharing()` ngay khi mở. Bỏ lời gọi đó. Thay ô mật khẩu gộp mã phòng bằng link và mật khẩu riêng. Xóa phụ thuộc địa chỉ VPS mặc định trong luồng Windows. Cập nhật trạng thái, thông báo lỗi và tiêu đề cửa sổ còn ghi TURN.
- Giữ nút dừng khả dụng trên host. Không để cửa sổ tự ẩn làm mất quyền ngắt chia sẻ. Không làm hiện mật khẩu trên màn hình đang được truyền. Thông báo khi thay đổi màn hình hoặc encoder buộc tạo link mới.
- Cập nhật `README.md` theo quy trình dùng và build thực tế. Chỉ thay `dist/rust-kvm.exe` sau khi build và kiểm thử đạt. Giữ một EXE phát hành. Không xóa gói Ubuntu, tắt dịch vụ VPS hay gửi EXE và thông tin phiên ra ngoài trong phạm vi công việc này.

## 4. Tiêu chí nghiệm thu

- [ ] Build từ thư mục sạch với bước chuẩn bị helper đã được ghi lại. Không cần TURN password. EXE hoạt động khi máy người dùng chưa cài cloudflared.
- [ ] Chỉ mở app trên máy điều khiển không tạo helper, không liên lạc VPS cũ. Host chỉ tạo một tunnel khi bấm chia sẻ. Không yêu cầu lệnh, quyền quản trị hoặc chuyển tiếp cổng.
- [ ] Kiểm thử tự động bằng dữ liệu giả qua loopback. Kiểm tra đúng và sai mật khẩu, link giả, hai kênh bị trộn, kết nối đồng thời, gói quá lớn, ngắt một kênh và timeout. Không phát ảnh hay nhận input khi xác thực chưa hoàn tất.
- [ ] Thử Quick Tunnel thật với hai máy được phép trên hai mạng khác nhau. Kiểm tra khung hình liên tục, đổi kích thước, F11, gõ phím, kéo chọn, Ctrl+C/V và clipboard hai chiều. Ghi FPS và độ trễ thực đo nếu đo được.
- [ ] Để yên ít nhất 30 phút rồi thao tác lại, ngắt mạng tạm thời, đóng viewer, dừng host và thoát app trong lúc khởi tạo. Xác nhận không còn tiến trình con, link cũ hết hiệu lực và không kẹt phím hoặc nút chuột.
- [ ] Báo rõ bước nào chỉ chạy trên một máy và bước nào chưa kiểm chứng. Không coi build thành công là đã thử kết nối qua Internet.

Sau khi hoàn tất phần chuẩn bị helper và đồng bộ lockfile, kiểm tra tại thư mục gốc bằng PowerShell.

```powershell
cargo fmt --check
cargo test --locked --release --features windows-app
cargo build --locked --release --bin rust-kvm --features windows-app
```

Tài liệu Cloudflare liên quan gồm [Quick Tunnels](https://developers.cloudflare.com/tunnel/get-started/quick-tunnels/), [giao thức cho ứng dụng công khai](https://developers.cloudflare.com/cloudflare-one/networks/connectors/cloudflare-tunnel/routing-to-tunnel/protocols/) và [WebSocket, timeout và keepalive](https://developers.cloudflare.com/network/websockets/).
