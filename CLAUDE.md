# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

本仓库的协作规则、构建与测试命令、架构说明和已知陷阱统一维护在共享文档里：

@docs/AGENT_GUIDE.md

开始任何任务前先完整读取上面的共享文档。本文件与 [AGENTS.md](AGENTS.md) 都只做引用；新增或修改约定只改 [docs/AGENT_GUIDE.md](docs/AGENT_GUIDE.md)，不要在两个入口各写一份。

- 日常入口是 `crates/desktop-client`（`prismadesk-desktop`），默认严格主控；只有显式开启才接受远控。
- `cargo test --workspace` 会运行真实抓屏、音频、剪贴板和隐私遮罩测试，会干扰当前桌面；先看共享文档的「测试」一节。
- `client.json` 含访问密码、`identity_secret` 和集群密钥，不要提交、打印或写进命令历史。
