# rustfs-cli

RustFS / S3 文件管理命令行。为「智能体能安心调用」而设计：每条命令都有
`--json`、错误走 stderr 且带非零退出码、路径有短别名。

不依赖 `aws-sdk-s3` —— 那个 SDK 会把编译时间推到几分钟、依赖树推到两百多个
crate，而这里只需要五个动词。SigV4 用 `sha2` + `hmac` 手写，约 250 行。

## 安装

```bash
cargo build -p rustfs-cli --release
# 产物：target/release/rustfs-cli
```

## 配置

凭据优先从环境变量读，其次读配置文件。**配置文件里有明文密钥**，所以
程序会检查权限，同组或其他用户可读时直接拒绝运行。

```bash
mkdir -p ~/.config/rustfs-cli
cat > ~/.config/rustfs-cli/config.json <<'EOF'
{
  "endpoint": "http://10.10.10.198:9000",
  "region": "us-east-1",
  "access_key": "你的账号",
  "secret_key": "你的密码",
  "bucket": "company-archive",
  "home": "研发部/杨文涛/",
  "shared": "研发部/共享/"
}
EOF
chmod 600 ~/.config/rustfs-cli/config.json
```

环境变量（优先级更高，适合临时切换）：

| 变量 | 覆盖 |
|---|---|
| `RUSTFS_ENDPOINT` | 服务端地址 |
| `RUSTFS_REGION` | 签名区域 |
| `RUSTFS_ACCESS_KEY` | 账号 |
| `RUSTFS_SECRET_KEY` | 密码 |
| `RUSTFS_BUCKET` | 桶 |
| `RUSTFS_HOME` | 个人目录前缀 |
| `RUSTFS_SHARED` | 共享目录前缀 |

## 路径别名

| 写法 | 展开成 |
|---|---|
| `me:/notes/x.md` | `研发部/杨文涛/notes/x.md` |
| `me:` | 个人目录 |
| `shared:/模板/` | `研发部/共享/模板/` |
| `/研发部/杨文涛/a` | 桶根开始的完整路径 |

别名不用 `~/`：那个前缀会被 shell 展开成 `$HOME`，程序永远看不到波浪号。

`me:` / `shared:` 展开后会校验没跑出对应目录，`me:/../刘云/x` 会在本地就被
拒绝 —— 服务端策略也会拦，但本地拦下来能给出更清楚的错误。

## 命令

```bash
rustfs-cli ls [路径]              # 列一层
rustfs-cli tree [路径]            # 递归列全部文件
rustfs-cli upload <本地> [远端]   # 远端以 / 结尾当目录，否则当新文件名
rustfs-cli download <远端> [本地] # 本地是目录则保留原名
rustfs-cli cat <远端>             # 内容打到 stdout
rustfs-cli cp [-r] <源> <目标>    # 复制
rustfs-cli mv [-r] <源> <目标>    # 移动（复制 + 删源）
rustfs-cli rm [-r] <路径...>      # 删除；删目录必须加 -r，幂等
rustfs-cli mkdir <路径>           # 建目录（零字节占位对象）
rustfs-cli share <路径>           # 预签名下载链接
rustfs-cli stat <路径>            # 看大小与是否存在
rustfs-cli whoami                 # 当前配置（不打印密钥）
```

全局开关：`-r`/`--recursive`、`--json`、`--bucket <名>`、`--pages <n>`、
`--max-bytes <n>`。

### cp / mv 的语义

和系统 `cp` / `mv` 对齐：

| 目标 | 行为 |
|---|---|
| 已存在的目录 | 拷成 `目标/源名` |
| 不存在 | 当成新的**文件名**（相当于改名） |
| 源是目录 | 必须加 `-r`，否则拒绝 |

`rm` 对目录同样要求 `-r`：不加就是拒绝，而不是静默地只删掉目录占位对象
——「删了但 ls 还在」比报错难查得多。

```bash
rustfs-cli cp me:/报告.pdf me:/备份/        # → 备份/报告.pdf
rustfs-cli cp me:/报告.pdf me:/终版.pdf     # → 改名
rustfs-cli cp -r me:/项目/ me:/项目备份/    # 整目录
rustfs-cli mv me:/草稿.txt shared:/          # 移到共享目录
```

**`cp` 走服务端 `CopyObject`**，数据不经过本机 —— 1 GB 的文件也是秒级，
不占本地带宽和磁盘。

**`mv` 不是原子的**：S3 没有 rename，它是「拷贝 + 删源」两步。拷贝有
任何一项失败时**源不会删**，你会收到明确的错误和失败清单。宁可留两份，
也不丢数据。

## 给智能体用

- **一律加 `--json`**：stdout 只有一个 JSON 对象，`ok` 字段判断成败。
- 失败时退出码非 0，且错误 JSON 走 **stderr**，所以 `| jq` 不会被污染。
- 退出码：参数/配置错误 `2`，服务端错误是 HTTP 状态码（如 `403`）。

```bash
$ rustfs-cli ls me: --json
{"count":2,"entries":[{"key":"研发部/杨文涛/a.txt","name":"a.txt","size":31,"type":"file",...}],"ok":true,"prefix":"研发部/杨文涛/","truncated":false}
```

## 权限

账号的策略只允许访问个人目录和共享目录。访问同事目录会得到
`403 AccessDenied`，工具会把这条翻译成人话：

```
错误： 服务端拒绝：HTTP 403 AccessDenied（当前账号对该路径没有权限；
       你只能访问自己的个人目录和共享目录） Access Denied
```

## 已知限制

- **传输是明文 HTTP**。凭据和文件内容都不加密，只适合在可信内网用。
  换到外网前必须把 endpoint 换成 https。
- 单个对象整份读进内存的只有 `cat`，默认上限 8 MiB（`--max-bytes` 可调）。
  `upload` / `download` 都是流式，多大都不进内存。
- 没有分片上传。单次 PUT 的上限取决于服务端配置（RustFS 默认 5 GiB）。
- `mv` 不是原子操作，见上文。中断时可能两侧都有数据。
- 目录操作逐个对象进行，没有批量接口。一个几千文件的目录会发几千个请求，
  `--pages` 控制最多翻多少页。
