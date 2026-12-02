# remote-tools

让 Gemini 网页版读写你指定的本地目录。把 **remote-tools** 作为自定义 MCP 应用接入 Gemini 的「个性化智能服务 → 关联应用」后，你可以在对话里让 Gemini 搜索项目、阅读文件、查看图片，或把修改写回磁盘。需要运行脚本时，还可以从本机控制台开启命令执行。

这是一个用 Rust 编写的 MCP Streamable HTTP 服务。文件保存在你的机器上，Gemini 通过工具调用取得所需内容。先用一个只放测试文件的目录试用，例如放入一份 `notes.md`，然后让 Gemini「读取 notes.md，把待办事项另存为 todo.md」。

## 开放访问前要知道什么

**remote-tools 本身不做用户认证。任何能够直接访问 MCP 接口的进程，都能调用当前已启用的工具。** Compose 默认只向宿主机的 `127.0.0.1:8765` 发布端口。本机进程仍能访问它。供 Gemini 使用时，请在公网入口配置身份验证和访问策略，并且只转发 `/mcp`。本地管理页和工具开关应留在回环地址上。

| 你授予的能力 | 对数据和机器的影响 |
| --- | --- |
| 搜索、读取文件或图片 | 工具返回的内容会发送给 Gemini。只挂载你愿意交给 Gemini 处理的目录，密钥、令牌和私人文件应放在目录外。 |
| 写入、编辑 | 更改直接落盘，同名文件可能被覆盖。建议对重要文件启用版本控制或保留备份。 |
| 执行命令 | Shell 可以修改或删除工作区内的文件。容器模式为每次调用隔离进程、网络和临时目录，只读挂载系统工具，不挂载宿主机 Docker 套接字。之后若在宿主机运行被修改的脚本，脚本将使用宿主机权限。 |

控制台开关对整个服务生效。允许多名用户通过代理登录，就意味着他们共享同一个工作区和同一组工具。

## 先在本机运行

需要支持 Linux 容器的 Docker 引擎和 Compose。命令沙箱使用 bubblewrap、Linux 用户命名空间和仓库附带的 seccomp 配置。以普通用户运行下列命令。首次试用会创建一个单独的工作区。

```sh
git clone https://github.com/wong-aka-albert/remote-tools.git
cd remote-tools

mkdir -p "$HOME/remote-tools-workspace" "$HOME/.config/remote-tools"
cp -n deploy/tools.json "$HOME/.config/remote-tools/tools.json"

cat > .env <<ENV
MCP_WORKSPACE="$HOME/remote-tools-workspace"
MCP_CONFIG_DIR="$HOME/.config/remote-tools"
MCP_UID=$(id -u)
MCP_GID=$(id -g)
ENV

docker compose up -d --build
```

打开[本地工具管理页](http://127.0.0.1:8765/)，核对工作区和已启用的工具。要使用已有目录，把 `.env` 中的 `MCP_WORKSPACE` 改为该目录的绝对路径，再运行 `docker compose up -d`。该目录需允许配置的用户读写。默认情况下服务和命令合计限 1 核 CPU、512 MiB 内存。

| 工具 | 用途 |
| --- | --- |
| `glob`、`grep` | 查找文件名、搜索文本，返回工作区相对路径 |
| `read`、`write`、`edit` | 分行读取 UTF-8 文本、写入整个文件、替换唯一匹配的文本。单文件上限 1 MiB |
| `read_image`、`write_image` | 读取或保存 PNG、JPEG、WebP、GIF。单图上限 8 MiB、1600 万像素 |
| `exec_command` | 在工作区运行 Linux Shell 命令。默认超时 30 秒，最长 120 秒，最多返回 64 KiB 的合并输出 |

示例配置默认启用文件和图片工具，关闭命令执行。本机管理页可以随时切换工具，新调用立即生效，服务重启后恢复 `tools.json` 中的设置。要始终禁用命令执行，把 `allow_command_execution` 设为 `false`，再运行 `docker compose restart`。

## 通过 Cloudflare Zero Trust 接入 Gemini

Gemini 由 Google 后端发起 MCP 请求，需要公网可达的 HTTPS 地址。下面用 `mcp.example.com` 举例，请替换成自己的域名。整条请求路径是 **Gemini → Cloudflare Access 验证身份 → Tunnel → 本机 MCP 服务**。也可以使用其他支持 MCP 客户端 OAuth 登录并能限制访问账号的反向代理。[Google MCP 连通性说明](https://developers.google.com/connected-apps/gpc/troubleshooting)

1. **让服务识别你的域名。** 在本地 `.env` 增加一行 `MCP_ALLOWED_HOST=mcp.example.com`，运行 `docker compose up -d`。这个设置用于校验 HTTP Host，访问身份由下一步的代理验证。
2. **先配置谁能访问。** 在 Cloudflare Zero Trust 的 **Access controls → Applications** 中，为该域名创建自托管应用。添加 Allow 策略，只允许自己的邮箱或指定身份组。在应用设置中启用 **Managed OAuth**，让 Gemini 能发现授权端点并引导用户登录。[Cloudflare Managed OAuth](https://developers.cloudflare.com/cloudflare-one/access-controls/applications/http-apps/managed-oauth/)
3. **只转发 MCP 路径。** 在运行服务的宿主机上启动 `cloudflared`。给 Tunnel 添加 **Published application** 路由，主机名填 `mcp.example.com`，路径填 `^/mcp$`，源服务填 `http://127.0.0.1:8765`。在路由的 Access 设置中启用 **Protect with Access**，填入对应团队名和应用 AUD，让连接器在回源前也校验 Access JWT。不要为这个服务添加覆盖整个域名的通配回源路由。[创建 Tunnel](https://developers.cloudflare.com/tunnel/get-started/) · [回源 Access 参数](https://developers.cloudflare.com/tunnel/reference/origin-parameters/#access)
4. **验证匿名访问被拦截。** 在终端运行下方命令。采用上述 Managed OAuth 配置时，应收到 `401` 和指向 OAuth 发现信息的 `WWW-Authenticate` 响应头。如果匿名请求拿到了工具列表，先关闭公网路由并检查 Access 策略，再继续连接 Gemini。[Cloudflare 授权流程](https://developers.cloudflare.com/cloudflare-one/access-controls/applications/http-apps/managed-oauth/#authorization-flow)

   ```sh
   curl -i https://mcp.example.com/mcp \
     -H 'Content-Type: application/json' \
     -H 'Accept: application/json, text/event-stream' \
     --data '{"jsonrpc":"2.0","id":1,"method":"tools/list"}'
   ```

5. **在 Gemini 添加应用。** 打开[个性化智能服务中的关联应用](https://gemini.google.com/customize/connectors)，选择添加自定义 MCP 应用。使用开发者模式的账号也可以在 **Settings → Gemini Apps Developer Mode → Create new** 进入连接表单。填写 `https://mcp.example.com/mcp`，在其他设置中查看该应用的 OAuth 重定向 URI。在 Access 的 **Allowed redirect URIs** 中加入 Google 要求的该应用全部六条精确地址。使用动态客户端注册时，客户端 ID 和密钥可留空。[Gemini 连接步骤](https://developers.google.com/connected-apps/mcp/dev-mode/usage) · [Google 回调地址要求](https://developers.google.com/connected-apps/gpc/troubleshooting)
6. **登录并试用。** 在 Gemini 里继续连接，使用 Access 策略允许的账号登录。核对并保存发现的工具，在新对话中选中这个关联应用，先让它列出测试目录里的 Markdown 文件。之后若在本机开关工具，在 Gemini 中重新同步工具列表即可。
