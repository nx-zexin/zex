#!/usr/bin/env bash
# 飞书连接体检：不开界面，只问飞书服务器"这个应用现在能不能用"。
#
# 用法：
#   ./scripts/feishu-check.sh                    # 读 ~/.zex/config.json
#   ./scripts/feishu-check.sh <app_id> <secret>  # 手填凭证
#
# 三步分别对应三个最容易配错的地方，任何一步失败都能直接定位到
# 飞书后台的哪一页没配好。

set -uo pipefail

CONFIG="${HOME}/.zex/config.json"

if [[ $# -ge 2 ]]; then
    APP_ID="$1"
    APP_SECRET="$2"
else
    if [[ ! -f "$CONFIG" ]]; then
        echo "找不到 $CONFIG，也没有手填凭证。" >&2
        exit 2
    fi
    APP_ID=$(python3 -c "
import json,sys
c=json.load(open('$CONFIG'))['im_channels']['feishu']
print(c['app_id'])" 2>/dev/null)
    APP_SECRET=$(python3 -c "
import json,sys
c=json.load(open('$CONFIG'))['im_channels']['feishu']
print(c['app_secret'])" 2>/dev/null)
    if [[ -z "${APP_ID:-}" || -z "${APP_SECRET:-}" ]]; then
        echo "配置里没有飞书凭证。先在 设置 → 连接 里填一次，或手动传参。" >&2
        exit 2
    fi
fi

api() {
    # $1=路径 $2=JSON body $3=可选 token
    local url="https://open.feishu.cn$1"
    if [[ -n "${3:-}" ]]; then
        curl -sS -X POST "$url" \
            -H 'Content-Type: application/json' \
            -H "Authorization: Bearer $3" \
            -d "$2" --max-time 20
    else
        curl -sS -X POST "$url" \
            -H 'Content-Type: application/json' \
            -d "$2" --max-time 20
    fi
}

echo "=== ① 凭证 ==="
TOKEN_JSON=$(api /open-apis/auth/v3/tenant_access_token/internal \
    "{\"app_id\":\"$APP_ID\",\"app_secret\":\"$APP_SECRET\"}")
CODE=$(echo "$TOKEN_JSON" | python3 -c "import json,sys;print(json.load(sys.stdin).get('code'))" 2>/dev/null)
TOKEN=$(echo "$TOKEN_JSON" | python3 -c "import json,sys;print(json.load(sys.stdin).get('tenant_access_token',''))" 2>/dev/null)

if [[ "$CODE" == "0" && -n "$TOKEN" ]]; then
    echo "  ✅ App ID / Secret 正确"
else
    echo "  ❌ 凭证不对（code=$CODE）"
    echo "     去「凭证与基础信息」页重新复制。注意别把 App ID 和 Secret 弄反。"
    echo "$TOKEN_JSON" | head -3
    exit 1
fi

echo
echo "=== ② 长连接 ==="
WS_JSON=$(api /callback/ws/endpoint "{\"AppID\":\"$APP_ID\",\"AppSecret\":\"$APP_SECRET\"}")
WS_CODE=$(echo "$WS_JSON" | python3 -c "import json,sys;print(json.load(sys.stdin).get('code'))" 2>/dev/null)
WS_URL=$(echo "$WS_JSON" | python3 -c "
import json,sys
print((json.load(sys.stdin).get('data') or {}).get('URL',''))" 2>/dev/null)

if [[ "$WS_CODE" == "0" && -n "$WS_URL" ]]; then
    echo "  ✅ 能拿到长连接地址（事件订阅方式已配对）"
else
    echo "  ❌ 拿不到长连接地址（code=$WS_CODE）"
    echo "     去「事件与回调」把订阅方式改成「使用长连接接收事件」，"
    echo "     再订阅 im.message.receive_v1。注意只支持企业自建应用。"
    exit 1
fi

echo
echo "=== ③ 发消息权限 ==="
CHATS=$(curl -sS "https://open.feishu.cn/open-apis/im/v1/chats?page_size=20" \
    -H "Authorization: Bearer $TOKEN" --max-time 20)
CHAT_COUNT=$(echo "$CHATS" | python3 -c "
import json,sys
d=json.load(sys.stdin)
print(len((d.get('data') or {}).get('items') or []))" 2>/dev/null)

if [[ "${CHAT_COUNT:-0}" -gt 0 ]]; then
    echo "  ✅ 机器人在 $CHAT_COUNT 个会话里："
    echo "$CHATS" | python3 -c "
import json,sys
d=json.load(sys.stdin)
for c in ((d.get('data') or {}).get('items') or []):
    print('     -', c.get('name'), '→', c.get('chat_id'))"
else
    echo "  ⚠️  机器人不在任何会话里。把它拉进一个群，或者直接私聊它一次。"
fi

echo
echo "=== 结论 ==="
echo "  凭证、长连接地址都正常。剩下的只有两种可能："
echo "    · 权限没开通 / 改了权限没发布版本 → 能连上但发不出消息"
echo "    · 事件没订阅 im.message.receive_v1 → 能连上但收不到消息"
echo
echo "  最终验证：在飞书里给机器人发一句话。"
echo "    · 收到自己 open_id 的提示 → 链路全通，把它加进「允许的用户」"
echo "    · 什么都不回       → 看 ~/.zex/logs/zex.log 里的 zex_im 记录"
