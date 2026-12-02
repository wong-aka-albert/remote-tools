# remote-tools

**remote-tools** 是一个用 Rust 编写的通用 MCP 服务。任何支持 **MCP Streamable HTTP** 的客户端都可以连接它，在你指定的本地工作区里搜索文件、读写文本和图片。需要运行脚本时，可以从本机控制台开启沙箱命令执行。

典型应用场景：通过「个性化智能服务」为 Gemini 网页版增加本地文件操作能力。

## 开放访问前要知道什么

**remote-tools 本身不做用户认证。任何能够直接访问 MCP 接口的进程，都能调用当前已启用的工具。** Compose 默认只向宿主机的 `127.0.0.1:8765` 发布端口。本机进程仍能访问它。需要从其他机器或云端连接时，应先在反向代理配置身份验证和访问策略，再转发 `/mcp`。本地管理页和工具开关应留在回环地址上。

| 你授予的能力 | 对数据和机器的影响 |
| --- | --- |
| 搜索、读取文件或图片 | 工具返回的内容会交给发起调用的客户端。如果客户端使用云端模型，文件内容也可能发送给模型提供方。请把密钥、令牌和私人文件放在工作区外。 |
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

## 连接 MCP 客户端

在客户端添加 MCP 服务器，传输方式选择 **Streamable HTTP**。服务器地址取决于实际发起 HTTP 请求的位置。

| 客户端运行位置 | MCP 服务器地址 |
| --- | --- |
| 服务所在机器上的桌面客户端或命令行工具 | `http://127.0.0.1:8765/mcp` |
| 其他机器或云端服务 | 反向代理提供的 HTTPS 地址，例如 `https://mcp.example.com/mcp`。先按下文配置访问控制 |

连接后刷新工具列表。可以先在工作区放一份 `notes.md`，让客户端调用 `read` 读取它。如果在客户端里通过对话使用工具，可以试试「读取 notes.md，把待办事项另存为 todo.md」，然后在本地核对文件。

### 可用工具

| 工具 | 用途 |
| --- | --- |
| `glob`、`grep` | 查找文件名、搜索文本，返回工作区相对路径 |
| `read`、`write`、`edit` | 分行读取 UTF-8 文本、写入整个文件、替换唯一匹配的文本。单文件上限 1 MiB |
| `read_image`、`write_image` | 读取或保存 PNG、JPEG、WebP、GIF。单图上限 8 MiB、1600 万像素 |
| `exec_command` | 在工作区运行 Linux Shell 命令。默认超时 30 秒，最长 120 秒，最多返回 64 KiB 的合并输出 |

示例配置默认启用文件和图片工具，关闭命令执行。本机管理页可以随时切换工具，新调用立即生效，服务重启后恢复 `tools.json` 中的设置。要始终禁用命令执行，把 `allow_command_execution` 设为 `false`，再运行 `docker compose restart`。

## 使用 Cloudflare Zero Trust 提供远程访问

如果客户端运行在别处，可以用 Cloudflare Access 验证调用者身份，再通过 Tunnel 将请求转发到本机回环端口。下面用 `mcp.example.com` 举例，请替换成自己的域名。也可以选用其他能验证身份、限制访问账号且与客户端认证方式兼容的反向代理。

1. **让服务识别你的域名。** 在本地 `.env` 增加一行 `MCP_ALLOWED_HOST=mcp.example.com`，运行 `docker compose up -d`。这个设置用于校验 HTTP Host，访问身份由下一步的代理验证。
2. **先配置谁能访问。** 在 Cloudflare Zero Trust 的 **Access controls → Applications** 中，为该域名创建自托管应用。添加 Allow 策略，只允许自己的邮箱或指定身份组。在应用设置中启用 **Managed OAuth**，支持 OAuth 的 MCP 客户端就能发现授权端点并引导用户登录。[Cloudflare Managed OAuth](https://developers.cloudflare.com/cloudflare-one/access-controls/applications/http-apps/managed-oauth/)
3. **只转发 MCP 路径。** 在运行服务的宿主机上启动 `cloudflared`。给 Tunnel 添加 **Published application** 路由，主机名填 `mcp.example.com`，路径填 `^/mcp$`，源服务填 `http://127.0.0.1:8765`。在路由的 Access 设置中启用 **Protect with Access**，填入对应团队名和应用 AUD，让连接器在回源前也校验 Access JWT。不要为这个服务添加覆盖整个域名的通配回源路由。[创建 Tunnel](https://developers.cloudflare.com/tunnel/get-started/) · [回源 Access 参数](https://developers.cloudflare.com/tunnel/reference/origin-parameters/#access)
4. **验证匿名访问被拦截。** 在终端运行下方命令。采用上述 Managed OAuth 配置时，应收到 `401` 和指向 OAuth 发现信息的 `WWW-Authenticate` 响应头。如果匿名请求拿到了工具列表，先关闭公网路由并检查 Access 策略。[Cloudflare 授权流程](https://developers.cloudflare.com/cloudflare-one/access-controls/applications/http-apps/managed-oauth/#authorization-flow)

   ```sh
   curl -i https://mcp.example.com/mcp \
     -H 'Content-Type: application/json' \
     -H 'Accept: application/json, text/event-stream' \
     --data '{"jsonrpc":"2.0","id":1,"method":"tools/list"}'
   ```

## 接入示例 · Gemini 网页版

Gemini 的 MCP 请求由 Google 后端发起。按下面的步骤接入前，先准备一个受访问控制保护、Google 可以访问的 HTTPS 端点。[Google MCP 连通性说明](https://developers.google.com/connected-apps/gpc/troubleshooting)

1. 打开 Gemini 的「个性化智能服务 → 关联应用」，添加自定义 MCP 应用。使用开发者模式的账号也可以在 **Settings → Gemini Apps Developer Mode → Create new** 进入连接表单。填写你的 HTTPS 端点，例如 `https://mcp.example.com/mcp`。[Gemini 关联应用](https://gemini.google.com/customize/connectors) · [Gemini 连接步骤](https://developers.google.com/connected-apps/mcp/dev-mode/usage)
2. 在其他设置中查看该应用的 OAuth 重定向 URI。使用上文的 Cloudflare Access 配置时，在 **Allowed redirect URIs** 中加入 Google 要求的该应用全部六条精确地址。使用动态客户端注册时，客户端 ID 和密钥可留空。[Google 回调地址要求](https://developers.google.com/connected-apps/gpc/troubleshooting)
3. 回到 Gemini，使用获准的账号完成登录，核对并保存发现的工具。在新对话中选中这个关联应用，让它列出测试工作区里的 Markdown 文件。之后若在本机开关工具，在 Gemini 中重新同步工具列表即可。
