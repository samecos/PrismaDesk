# AGENTS.md

本文件是读取 `AGENTS.md` 的 agent 入口。PrismaDesk 的全部协作规则、构建与测试命令、架构说明和已知陷阱统一维护在：

[docs/AGENT_GUIDE.md](docs/AGENT_GUIDE.md)

开始任何任务前先完整读取共享文档。本文件与 [CLAUDE.md](CLAUDE.md) 都只做引用；新增或修改约定只改 [docs/AGENT_GUIDE.md](docs/AGENT_GUIDE.md)，不要在两个入口各写一份。

两条最容易踩的线先记住：

- `cargo test --workspace` 会运行真实抓屏、音频、剪贴板和隐私遮罩测试，会干扰当前桌面。
- `client.json`、`identity_secret`、集群密钥和访问密码不要提交、打印或写进命令历史。
