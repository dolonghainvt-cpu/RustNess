//! Định nghĩa công cụ (JSON schema theo chuẩn function calling) cho agent.

use crate::json::{self, Json};

fn prop(kind: &str, desc: &str) -> Json {
    json::obj(vec![("type", json::s(kind)), ("description", json::s(desc))])
}

fn func(name: &str, desc: &str, props: Vec<(&str, Json)>, required: &[&str]) -> Json {
    let params = json::obj(vec![
        ("type", json::s("object")),
        ("properties", json::obj(props)),
        ("required", Json::Arr(required.iter().map(|r| json::s(*r)).collect())),
    ]);
    json::obj(vec![
        ("type", json::s("function")),
        (
            "function",
            json::obj(vec![
                ("name", json::s(name)),
                ("description", json::s(desc)),
                ("parameters", params),
            ]),
        ),
    ])
}

pub fn schemas() -> Json {
    Json::Arr(vec![
        func(
            "shell",
            "Chạy lệnh bash trên máy ảo Arch Linux riêng của bạn (user 'agent', có sudo). Trả về exit_code, stdout, stderr.",
            vec![
                ("command", prop("string", "Lệnh bash cần chạy.")),
                ("timeout_secs", prop("integer", "Thời gian tối đa tính bằng giây (mặc định 120, tối đa 1800).")),
            ],
            &["command"],
        ),
        func(
            "read_file",
            "Đọc nội dung một file trên máy ảo của bạn.",
            vec![("path", prop("string", "Đường dẫn file (tương đối với /home/agent hoặc tuyệt đối)."))],
            &["path"],
        ),
        func(
            "write_file",
            "Ghi (ghi đè) nội dung một file trên máy ảo của bạn. Tự tạo thư mục cha nếu cần.",
            vec![
                ("path", prop("string", "Đường dẫn file đích.")),
                ("content", prop("string", "Toàn bộ nội dung file.")),
            ],
            &["path", "content"],
        ),
        func(
            "spawn_agent",
            "Tạo một agent con với máy ảo riêng để làm một phần việc độc lập. Kết quả của nó sẽ tự gửi về bạn khi xong.",
            vec![
                ("role", prop("string", "Vai trò ngắn của agent con, ví dụ 'backend-dev', 'tester'.")),
                ("goal", prop("string", "Nhiệm vụ cụ thể, đầy đủ để agent con làm việc độc lập.")),
                ("context", prop("string", "Thông tin nền tảng cần thiết (không bắt buộc).")),
            ],
            &["role", "goal"],
        ),
        func(
            "send_message",
            "Gửi tin nhắn cho một agent khác. Dùng to='parent' để gửi cho agent cha.",
            vec![
                ("to", prop("string", "ID agent nhận, hoặc 'parent'.")),
                ("content", prop("string", "Nội dung tin nhắn.")),
            ],
            &["to", "content"],
        ),
        func(
            "wait_message",
            "Tạm dừng máy ảo của bạn và chờ tin nhắn/kết quả từ agent khác. Trả về các tin nhắn nhận được.",
            vec![("timeout_secs", prop("integer", "Thời gian chờ tối đa tính bằng giây (mặc định 300)."))],
            &[],
        ),
        func("list_agents", "Liệt kê các agent đang có trong hệ thống và trạng thái của chúng.", vec![], &[]),
        func(
            "finish",
            "Kết thúc nhiệm vụ của bạn và gửi kết quả cuối cùng cho agent cha (hoặc cho người dùng nếu bạn là root). Không gọi khi agent con còn đang chạy.",
            vec![
                ("result", prop("string", "Kết quả cuối cùng, rõ ràng và đầy đủ.")),
                ("success", prop("boolean", "true nếu hoàn thành, false nếu thất bại.")),
            ],
            &["result"],
        ),
    ])
}
