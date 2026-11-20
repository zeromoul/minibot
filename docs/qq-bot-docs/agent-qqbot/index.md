# Agent 接入

> 源: https://bot.q.qq.com/wiki/agent-qqbot/

# Agent 接入

### QQ 机器人是什么

QQ 机器人，是基于 QQ 原生生态打造的一站式 Agent 管理与交互入口，专为需要调用各类 Agent 服务（如DeepSeek Harness、Workbuddy、OpenClaw等）的使用者设计。QQ 机器人本身不自带智能交互功能，它的核心作用是能够让各种 Agent 产品都能在 QQ 上"安家落户"，您可以通过 QQ 像与朋友聊天一样，随时随地给这些"QQ Bot"发送消息，实现一站式的管理与调用。

QQ 机器人支持文字、图片、视频、文件等多种消息类型，无论在手机端还是电脑端，都能贴合您的日常使用习惯，让 Agent 服务能轻松和 QQ 联动起来。

QQ 机器人创建：登录 [QQ开放平台  (opens new window)](https://q.qq.com/#/apps) 创建机器人。

> 👉 如想体验完整的 QQ 机器人服务，可参考 [QQ Bot介绍与接入指南  (opens new window)](https://bot.q.qq.com/wiki) ，登录 [QQ开放平台  (opens new window)](https://q.qq.com/#/apps) 后，完善主体认证，进入机器人管理端，全面管理 QQ 机器人。

![](https://qq-ai.cdn-go.cn/web/bot-docs/-/v1.51.0/assets/img/image66.ffa11b67.png)
> ⭐划重点啦！想用 QQ Bot，有个小前提——你得先装好任意一种 Agent 服务（比如 DeepSeek Harness、Workbuddy 都可以），这就相当于给机器人装上"大脑"，不然QQ Bot就只是个"空壳子"。至于怎么装 Agent 服务、怎么关联QQ Bot，还有本地部署、云部署的具体步骤，下面会讲，跟着操作就好！

### QQ 机器人的优势

* **全民入口，毫无门槛**：几乎人人都有的 QQ 账号，使用 QQ 机器人无需注册新平台，直接上手就能开启智能交互，真正做到使用零门槛。
* **极速部署，三步搞定**：接入方式极其简便，只需简单三步：创建机器人、安装QQ插件、扫码连接，即可轻松完成配置。
* **自然交互，无需学习**：沿用日常聊天的操作习惯，无需额外学习复杂操作，兼容各类常见消息，无论是日常生活、工作场景，都能全方位满足您的交互需求。
* **全生态联动，持续迭代**：QQ Bot深度对接 DeepSeek Harness、Workbuddy、OpenClaw等多 Agent 生态，QQ 官方原生开源插件，功能持续优化。

### QQ 机器人适用场景

QQ Bot 适配生活、工作、学习等多类场景，满足多样化智能交互需求，核心应用场景包括：

* **日常便捷交互**：通过 QQ 发送指令，快速调用 Agent功能，无需切换其他应用，提升操作效率；
* **多端协同办公**：电脑端、手机端同步操作，交互记录、任务进度实时同步，适配办公室、户外、通勤等多场景办公需求；
* **多模态信息传递**：支持文字、语音、图片、视频、文件等消息上下行，轻松完成各类信息的发送与接收，适配复杂沟通场景；
* **多场景定制适配**：单个 QQ 账号可创建多个独立 QQ Bot，分别对接不同云智工具、适配不同使用场景，按需调配更灵活。

![](https://qq-ai.cdn-go.cn/web/bot-docs/-/v1.51.0/assets/img/image2.4c65846b.png) ![](https://qq-ai.cdn-go.cn/web/bot-docs/-/v1.51.0/assets/img/image3.6e4be62c.png)

## 快速创建一个 QQ 机器人

QQ 开放平台提供快速登录创建机器人服务，三步即可创建一个可用的QQ Bot，用于接入各类 Agent 部署工具。

1. 在浏览器或手机 QQ 中点击打开 [QQ开放平台  (opens new window)](https://q.qq.com/#/apps)，使用 QQ账号登录。

![](https://qq-ai.cdn-go.cn/web/bot-docs/-/v1.51.0/assets/img/image67.69ae7e1b.png)

2. 点击**创建机器人**（点击后会立刻成功，此时 QQ 机器人会给你 QQ 发送一条消息，头像昵称可按用户喜好自定义编辑）。

![](https://qq-ai.cdn-go.cn/web/bot-docs/-/v1.51.0/assets/img/image68.39726b5d.png)

3. 根据你安装 Agent 产品的指引，用手机 QQ扫码 或填入 AppID 和 AppSecret，配置成功即可通过 QQ 使唤你的 Agent。

![](https://qq-ai.cdn-go.cn/web/bot-docs/-/v1.51.0/assets/img/image69.e4ae765e.png)
> 图片 1-3

> 👉 如想体验完整的 QQ 机器人服务，可参考 [QQ Bot介绍与接入指南  (opens new window)](https://bot.q.qq.com/wiki) ，登录 [QQ开放平台  (opens new window)](https://q.qq.com/#/apps)后，完善主体认证，进入机器人管理端，全面管理 QQ 机器人。

## Agent 快速接入QQ Bot指南

### DeepSeek Harness 接入QQ Bot

> 👉 一个让 QQ Bot 秒变 AI 智能体的插件，基于 DeepSeek Harness（dsh）构建。
>
> 👉 项目地址：[QQ Bot接入DeepSeek Harness（dsh）官方插件  (opens new window)](https://github.com/tencent-connect/dsh-qqbot)

开始前，请先根据 [DeepSeek Harness 开发者预览版  (opens new window)](https://www.deepseek.com/harness)，完成 dsh 的初始化和模型配置，确保环境就绪。

**接入步骤：**

1. 安装到 dsh profile

```
npx @deepseek-ai/dsh plugin --profile qqbot add @tencent-connect/dsh-qqbot
```

1

2. 启动

```
npx @deepseek-ai/dsh --profile qqbot
```

1

3. 首次启动扫码绑定

👉建议升级至 0.4.0 以上版本扫码，支持点击链接在浏览器打开，避免部分终端二维码渲染错位的问题，以及连接异常
![](https://qq-ai.cdn-go.cn/web/bot-docs/-/v1.51.0/assets/img/image65.63ded4d7.png)

#### 开启群 always模式

设置机器人获取全量消息后，可在 cordis.patch.yaml 开启 always模式

```
- id: im-qqbot
    name: '@tencent-connect/dsh-qqbot'
    config:
      requireMention: false
```

1  
2  
3  
4

### Workbuddy 接入QQ Bot

解锁办公协同、任务管理、日程提醒等能力，让 QQ Bot 成为办公效率神器。

* 👉 Workbuddy 官方网站：[WorkBuddy - AI Agent 办公新范式  (opens new window)](https://www.codebuddy.cn/work/)
* 👉 WorkBuddy 接入 QQ 指南：[WorkBuddy 接入 QQ 指南 | 腾讯云代码助手 CodeBuddy  (opens new window)](https://www.codebuddy.cn/docs/workbuddy/QQ-Guide)

**接入步骤：**

1. 安装后打开 WorkBuddy设置，点击**助理设置**，选择「QQ 机器人集成」配置。

![](https://qq-ai.cdn-go.cn/web/bot-docs/-/v1.51.0/assets/img/image52.d1973d12.png)

2. 连接方式：推荐使用 **扫码绑定**，使用手机QQ扫码二维码， 连接你的QQ Bot，确认绑定即可。

![](https://qq-ai.cdn-go.cn/web/bot-docs/-/v1.51.0/assets/img/image53.73f4282d.png)

3. 绑定成功后，即可开启对话。

![](https://qq-ai.cdn-go.cn/web/bot-docs/-/v1.51.0/assets/img/image54.d920fd06.png)

### OpenClaw 接入 QQ Bot

OpenClaw 官方提供 QQ Bot 插件，按下方步骤安装并绑定即可接入。若已接入用户遇到兼容性问题，见下方「[升级 QQ Bot 插件](#%E5%8D%87%E7%BA%A7-qq-bot-%E6%8F%92%E4%BB%B6-2026-7-1-2-%E5%85%BC%E5%AE%B9%E6%80%A7%E5%8F%98%E6%9B%B4)」。

#### 安装 QQ Bot 插件

**方式一：onboard 引导绑定**

```
openclaw onboard
```

1

**方式二：手动安装**

```
openclaw plugins install @tencent-connect/openclaw-qqbot@latest
```

1

> 说明：OpenClaw 2026.5.2 版本起，所有插件改为动态下载方式，升级后内置版 QQ 插件需重新安装才能使用。使用独立版 qqbot 插件不受影响，低版本用户无需操作。

#### OpenClaw 3.31 之后的版本

**方式一**（适合 OpenClaw 4.26 之后的版本）：

1. OpenClaw 配置消息通道时，选择 **QQ Bot**，回车。

![](https://qq-ai.cdn-go.cn/web/bot-docs/-/v1.51.0/assets/img/image7.cb70da3d.png)

2. 选择**扫码绑定**，通过手机扫码

![](https://qq-ai.cdn-go.cn/web/bot-docs/-/v1.51.0/assets/img/image8.26c3e6fe.png) ![](https://qq-ai.cdn-go.cn/web/bot-docs/-/v1.51.0/assets/img/image9.07475fe0.png)

3. 使用手机QQ扫描二维码，选择需要绑定的机器人：

![](https://qq-ai.cdn-go.cn/web/bot-docs/-/v1.51.0/assets/img/image10.81c06880.png)

**方式二**（通用）：

1. 打开终端，在下面的命令中填入创建 QQ 机器人的 AppID 和 AppSecret【见图片1-3】，并运行完整命令：

```
openclaw channels add --channel qqbot --token "你的AppID:你的AppSecret"
```

1

2. 重启设备上的 OpenClaw 服务：

```
openclaw gateway restart
```

1

#### OpenClaw 3.31 以前的版本

如果您安装的是OpenClaw 3.31以前版本，或者想体验QQ Bot插件最新功能。

1. OpenClaw 安装成功后，打开终端，运行以下命令，一键安装/升级最新 OpenClaw QQ Bot 插件：

```
npx -y @tencent-connect/openclaw-qqbot-cli@latest update -y
```

1

![](https://qq-ai.cdn-go.cn/web/bot-docs/-/v1.51.0/assets/img/image11.51049dd9.png)

2. 使用手机QQ扫描上面的二维码，选择你创建需要绑定的QQ机器人。

![](https://qq-ai.cdn-go.cn/web/bot-docs/-/v1.51.0/assets/img/image10.81c06880.png)

#### 升级 QQ Bot 插件（2026.7.1-2 兼容性变更）

> ⚠️ **OpenClaw 2026.7.1-2 版本后存在兼容性问题**：`deps.runtime.channel.reply.formatInboundEnvelope` 已更名为 `formatAgentEnvelope`。内置版或 < 2.0.1 的独立版插件在高于 2026.7.1-2 的 OpenClaw 环境下处理消息会报错，需要升级到 2.0.1 及以上版本。

**怎么知道需要升级？** 升级后 QQ Bot 出现 `deps.runtime.channel.reply.formatInboundEnvelope is not a function` 报错，或插件版本 < 2.0.1 → 需要升级。

**怎么升级？** 任选一种方式，把下面的指令发给你的 QQ Bot，或在终端执行：

```
请在后台环境中执行命令"npx -y @tencent-connect/openclaw-qqbot-cli@latest"，完成qqbot插件的安装或更新操作：若当前环境未安装该qqbot插件，请直接执行安装流程；若已安装该插件，请执行对应版本的更新操作，操作完成后通知我。
```

1

**方式一：对话框升级**——把上面的指令直接发给你的 QQ Bot：

![](https://qq-ai.cdn-go.cn/web/bot-docs/-/v1.51.0/assets/img/image58.36c150d1.png)

**方式二：终端升级**——登录部署机器，执行：

```
npx -y @tencent-connect/openclaw-qqbot-cli@latest
```

1

![](https://qq-ai.cdn-go.cn/web/bot-docs/-/v1.51.0/assets/img/image60.63222c75.png)

**方式三：第三方 Agent 对话升级**——把上面的指令发给本地 Workbuddy 等第三方 Agent，由其代为执行：

![](https://qq-ai.cdn-go.cn/web/bot-docs/-/v1.51.0/assets/img/image61.7e09499e.png) ![](https://qq-ai.cdn-go.cn/web/bot-docs/-/v1.51.0/assets/img/image62.3743dfe2.png)

**确认升级成功**：升级完成后，发送 `/bot-version` 确认版本 ≥ 2.0.1：

![](https://qq-ai.cdn-go.cn/web/bot-docs/-/v1.51.0/assets/img/image59.bbbadd28.png)

#### 群聊配置：群全量消息模式（always 模式）

群聊默认只有 @机器人 才会触发回复。想让机器人在群里自主接话，需要先在 QQ 侧放开群消息权限，再打开群全量消息模式（always 模式）。

**第一步：在 QQ 群内开放机器人权限**

进入群管理 → 群成员中点机器人头像进入资料页 → 右上角设置页，把「机器人可获取的群聊消息范围」设为**获取群内全部消息**，并打开「机器人主动在群聊内发言」。

![](https://qq-ai.cdn-go.cn/web/bot-docs/-/v1.51.0/assets/img/openclaw-group-permission.2461e129.png)

**第二步：开启群全量消息模式**

方式一：所有群默认全量回复（独立版插件 1.7.2 及以上、内置版插件 2026.6.6 及以上）

* 快捷指令：向机器人发送 `/bot-group-always on`；不带参数可查看当前状态，`off` 恢复仅 @ 时回复。

![](https://qq-ai.cdn-go.cn/web/bot-docs/-/v1.51.0/assets/img/openclaw-group-always.7b2a0d9c.png)

* 手动修改：
  + 单账号：`openclaw config set channels.qqbot.defaultRequireMention false`
  + 多账号：`openclaw config set channels.qqbot.accounts.<账号名>.defaultRequireMention false`

方式二：只给指定群开启群全量消息模式

1. 在目标群里 @机器人 发送「该消息中群组openID是啥」，拿到该群的 openID。
2. 在 `~/.openclaw/openclaw.json` 的 qqbot 配置里加上群白名单：

```
"qqbot": {
    "groups": {
        "<群openID>": {
            "requireMention": false
        }
    }
}
```

1  
2  
3  
4  
5  
6  
7

> 优先级从高到低：单群 `groups.{群openID}.requireMention` → 通配符 `groups."*".requireMention` → 账户级 `defaultRequireMention` → 默认 `true`（仅 @ 时回复）。

**第三步：开启群消息被动回复权限**

请确保 OpenClaw 版本为 2026.4.26 及以上。若使用 4.26~5.18 版本，还需打开群内被动回复权限，否则机器人只能用主动消息在群里回复——在 `~/.openclaw/openclaw.json` 中增加：

```
"messages": {
    "visibleReplies": "automatic",
    "groupChat": {
        "visibleReplies": "automatic"
    }
},
```

1  
2  
3  
4  
5  
6

配置完成后重启 OpenClaw 生效：

```
openclaw gateway restart
```

1

#### 多 Agent 玩法

**单机多账号**：一台机器跑多个机器人账号，分别绑定不同 Agent。

```
# 添加账号
openclaw channels add --channel qqbot --account bota --token "appid:secret"

# 添加 Agent
openclaw agents add agentA --workspace ~/.openclaw/workspace-agentA --non-interactive

# 绑定路由
openclaw agents bind --agent agentA --bind qqbot:bota
```

1  
2  
3  
4  
5  
6  
7  
8

**按群隔离人设**：同一个机器人，不同群使用不同 Agent。

1. 在 `~/.openclaw/openclaw.json` 中创建 Agent：

```
"agents": {
    "list": [
        {
            "id": "agentA",
            "name": "agentA",
            "workspace": "~/.openclaw/workspaces/agentA",
            "agentDir": "~/.openclaw/agents/agentA/agent"
        }
    ]
}
```

1  
2  
3  
4  
5  
6  
7  
8  
9  
10

2. 配置路由，把指定群绑到该 Agent（`id` 填群 openID，获取方式同上）：

```
"bindings": [
    {
      "agentId": "agentA",
      "match": {
        "channel": "qqbot",
        "accountId": "bota",
        "peer": {
          "kind": "group",
          "id": "<群openID>"
        }
      }
    }
]
```

1  
2  
3  
4  
5  
6  
7  
8  
9  
10  
11  
12  
13

#### 私聊流式回复

流式回复只在私聊（C2C）场景生效，开启后机器人边生成边发送，首字响应更快。

* 快捷指令（推荐）：私聊发送 `/bot-streaming on` 开启，`/bot-streaming` 查看当前状态，`/bot-streaming off` 关闭。

![](https://qq-ai.cdn-go.cn/web/bot-docs/-/v1.51.0/assets/img/openclaw-streaming-status.83baaf57.png) ![](https://qq-ai.cdn-go.cn/web/bot-docs/-/v1.51.0/assets/img/openclaw-streaming-on.efd583ff.png)

* 手动修改：
  + 插件 2.0.0 以上：`openclaw config set channels.qqbot.streaming.mode partial`
  + 插件 2.0.0 以下：`openclaw config set channels.qqbot.streaming true`

#### OpenClaw QQ Bot 交流群

遇到问题或有建议，欢迎扫码加入 OpenClaw QQ Bot 交流群：

![](https://qq-ai.cdn-go.cn/web/bot-docs/-/v1.51.0/assets/img/image64.1773bd74.png)

### Hermes Agent 接入QQ Bot

> Hermes Agent「爱马仕」自2026年发布便迅速走红🔥，它着重强调"可成长性"，不仅具备出色的记忆与回忆能力，还引入完整自我学习机制，能在使用中自主创建和优化技能，真正做到"越用越聪明"。

> Hermes Agent 内置 QQ Bot 通道可直接接入QQ机器人。安装Agent、配模型、接通道，三步开启体验，可快速完成对话通道链路搭建。

> 👉 Hermes Agent 官 QQ Bot 配置教程：[QQ Bot | Hermes Agent  (opens new window)](https://hermes-agent.nousresearch.com/docs/user-guide/messaging/qqbot)
>
> 👉 腾讯云部署 Hermes 教程：[玩转Hermes Agent｜使用Lighthouse快速部署  (opens new window)](https://cloud.tencent.com/developer/article/2653159?shareByChannel=link)

**接入步骤：**

1. Hermes 安装成功后，在终端运行以下命令，打开配置 Hermes 消息通道：

```
hermes gateway setup
```

1

2. 光标移动到对应位置，按**空格**选中，按回车确认到下一步

![](https://qq-ai.cdn-go.cn/web/bot-docs/-/v1.51.0/assets/img/image12.7d7e2cd4.png) ![](https://qq-ai.cdn-go.cn/web/bot-docs/-/v1.51.0/assets/img/image13.6643465a.png)

3. 按**空格**选择扫码连接方式，可以选择扫描二维码或手动填写 App ID/AppSecret 两种方式

![](https://qq-ai.cdn-go.cn/web/bot-docs/-/v1.51.0/assets/img/image14.e103ea28.png)

* **第一种方式**：扫描二维码，选择你的 QQ机器人 进行连接

![](https://qq-ai.cdn-go.cn/web/bot-docs/-/v1.51.0/assets/img/image15.d1e52a11.png)

* **第二种方式**：手动填写QQ机器人的 AppID/AppSecret

![](https://qq-ai.cdn-go.cn/web/bot-docs/-/v1.51.0/assets/img/image16.e60906a4.png)

4. 允许哪些用户使用，直接回车，下一步选择第一个**允许所有用户使用**

![](https://qq-ai.cdn-go.cn/web/bot-docs/-/v1.51.0/assets/img/image17.55d63d11.png) ![](https://qq-ai.cdn-go.cn/web/bot-docs/-/v1.51.0/assets/img/image18.7e7c84e5.png)

5. 设置主通道用于接收定时任务提醒，直接回车先留空

![](https://qq-ai.cdn-go.cn/web/bot-docs/-/v1.51.0/assets/img/image19.9f132535.png)

6. 运行以下命令，重新启动 Hermes 网关：

```
hermes gateway restart
```

1

7. 给你的QQ机器人发送一条消息，测试是否连接成功

![](https://qq-ai.cdn-go.cn/web/bot-docs/-/v1.51.0/assets/img/image20.91a1091e.png)

### LightVela 接入QQ Bot

> 免安装使用，云端托管 Hermes Agent

👉官方网站：[LightVela 云端专属个人 Agent | LightVela  (opens new window)](https://lightvela.com)

👉接入指南：[配置通道 - QQ | LightVela  (opens new window)](https://lightvela.com/docs/configuration/channel-qq)

1. 打开 LightVela 官网并注册登录，点击「我的智能体伙伴」。

![](https://qq-ai.cdn-go.cn/web/bot-docs/-/v1.51.0/assets/img/image55.131bbd09.png)

2. 在左侧边栏选择「通道」，选择 QQ，点击「连接」。

![](https://qq-ai.cdn-go.cn/web/bot-docs/-/v1.51.0/assets/img/image56.da46c478.png)

3. 选择「扫码连接」，点击「确认」，屏幕中出现二维码即可扫码连接 QQ 机器人。

![](https://qq-ai.cdn-go.cn/web/bot-docs/-/v1.51.0/assets/img/image57.abaed137.png)

### 第三方 Agent 接入

QQ 机器人扫码连接 SDK，在控制台展示二维码，用户使用手机 QQ 扫码后自动获取机器人的 AppID 与 AppSecret。

默认情况下扫码页面会将接入方统一显示为"第三方机器人"。如需在扫码页面展示你的平台名称，或有其他商务合作需求，请通过邮件与我们联系：qq\_bot\_api@tencent.com

👉 详细地址：[第三方 Agent 接入  (opens new window)](https://www.npmjs.com/package/@tencent-connect/qqbot-connector)

**系统要求：**

* Node.js >= 18.0.0

**安装：**

```
npm install @tencent-connect/qqbot-connector
```

1

#### 快速开始

\*\* Promise 风格 \*\*

始终在控制台打印二维码，扫码后返回凭据：

```
import { qrConnect } from '@tencent-connect/qqbot-connector';

try {
  const [{ appId, appSecret }] = await qrConnect();
  console.log('绑定成功！');
  console.log('AppID:', appId);
  console.log('AppSecret:', appSecret);
} catch (err) {
  console.error('绑定失败:', err.message);
}
```

1  
2  
3  
4  
5  
6  
7  
8  
9  
10

\*\* 回调风格 \*\*

通过 `displayQrCodeToConsole` 控制是否在控制台打印二维码，`onQrDisplayed` 始终会在轮询开始前回调二维码 URL：

```
import { startQrConnect } from '@tencent-connect/qqbot-connector';

// 不打印二维码到控制台，通过 onQrDisplayed 自行处理 URL
const stop = startQrConnect({
  onSuccess([{ appId, appSecret }]) {
    console.log('绑定成功！');
    console.log('AppID:', appId);
    console.log('AppSecret:', appSecret);
  },
  onFailure(err) {
    console.error('绑定失败:', err.message);
  },
  onQrDisplayed(url) {
    // 始终回调，可自行生成二维码图片、发送给用户等
    console.log('二维码链接:', url);
  },
  onQrExpired() {
    console.log('二维码已过期，正在刷新…');
  },
}, {
  displayQrCodeToConsole: false,
});

// 需要取消时调用 stop(" width="70%" style="display: block; margin: 0 auto;">
// stop();
```

1  
2  
3  
4  
5  
6  
7  
8  
9  
10  
11  
12  
13  
14  
15  
16  
17  
18  
19  
20  
21  
22  
23  
24  
25

#### API

`qrConnect(options?)`: `Promise<QrConnectCredentials[]>`

在控制台展示二维码并等待扫码，返回 Promise。

> 此模式下始终在控制台打印二维码（displayQrCodeToConsole 固定为 true，不可关闭）。如需自行处理二维码 URL 而不打印，请使用回调风格的 startQrConnect。

**参数：**

| 名称 | 类型 | 默认值 | 说明 |
| --- | --- | --- | --- |
| `options.source` | string | `''` | 接入平台标识，留空则显示为"第三方机器人" |
| `options.signal` | AbortSignal | — | 外部取消信号 |

**返回值：**

```
interface QrConnectCredentials {
  appId: string;
  appSecret: string;
}
```

1  
2  
3  
4

> **注意：** 绑定成功后返回的凭据类型是 `QrConnectCredentials[]` 数组。目前扫码仅支持绑定单个 QQ 机器人（数组长度为 1），未来可能会拓展支持同时绑定多个 QQ 机器人，建议业务侧提前做好对数组的遍历处理，以便后续平滑升级。

`startQrConnect(callbacks, options?)`: `() => void`

轮询等待扫码结果（回调风格）。返回一个 stop 函数，调用后可中止流程。

二维码过期后会自动刷新并重新轮询，直到用户扫码成功或主动取消。

**callbacks：**

| 名称 | 类型 | 说明 |
| --- | --- | --- |
| `onSuccess` | `(credentials: QrConnectCredentials[]) => void` | 扫码成功回调 |
| `onFailure` | `(error: Error) => void` | 失败或取消回调 |
| `onQrDisplayed?` | `(url: string) => void` | 二维码 URL 就绪，轮询开始前始终触发 |
| `onQrExpired?` | `() => void` | 二维码已过期，即将刷新（可选） |

**options：**

| 名称 | 类型 | 默认值 | 说明 |
| --- | --- | --- | --- |
| `options.displayQrCodeToConsole` | boolean | `true` | 是否在控制台打印二维码 |
| `options.source` | string | `''` | 接入平台标识，留空则显示为"第三方机器人" |
| `options.signal` | AbortSignal | — | 外部取消信号 |

\*\* 取消支持 \*\*

两种取消方式：

```
// 方式一：使用返回的 stop 函数
const stop = startQrConnect({ ... });
stop();

// 方式二：使用 AbortController
const ac = new AbortController();
qrConnect({ signal: ac.signal }).catch(console.error);
ac.abort();
```

1  
2  
3  
4  
5  
6  
7  
8

#### 协助与反馈

如在使用过程中遇到问题，欢迎前往以下地址查阅已有议题或提交新问题：

https://github.com/tencent-connect/openclaw-qqbot/issues

## QQ官方 OpenClaw 插件介绍

QQ官方 OpenClaw插件是由QQ开放平台团队自主研发、免费维护的开源插件，专为QQ Bot设计，用于衔接QQ Bot与OpenClaw服务，解锁更多智能交互功能，无需用户自行开发，上手即用，是QQ Bot核心功能的重要支撑。

原生OpenClaw QQ Bot插件仅作为消息通道，负责在 QQ 和 OpenClaw 之间传递消息。图片理解、语音转录、AI 画图等能力取决于你配置的 AI 模型以及在 OpenClaw 中安装的 skill，而非插件本身提供。

更多安装方法请参考文档：[QQ 机器人使用文档  (opens new window)](https://docs.qq.com/doc/DTFRyQURhT2ZvQ25J)

QQ官方 OpenClaw 插件更新日志：[插件更新日志  (opens new window)](https://github.com/tencent-connect/openclaw-qqbot)

![](https://qq-ai.cdn-go.cn/web/bot-docs/-/v1.51.0/assets/img/image36.6d6afb41.png)

## Skills 安装技巧

#### 腾讯云安装 clawhub 的 Skills

在 lighthouse 实例的应用管理页面上可以直接安装 skills，如图：

![](https://qq-ai.cdn-go.cn/web/bot-docs/-/v1.51.0/assets/img/image42.1c0fd086.png)

点击页面上【获取更多skills】的链接跳到[开源社区 ClawHub 的官网  (opens new window)](https://clawhub.ai/skills?sort=downloads)，选择你需要的 skills，注意这里 skills 的名字就是点击跳转某个 skills 的页面链接 URL 最后的内容：

![](https://qq-ai.cdn-go.cn/web/bot-docs/-/v1.51.0/assets/img/image43.f9718ca2.png)

确定名字后直接在 lighthouse 应用管理页面上点击【安装技能】即可。

#### 手动安装 clawhub 的 Skills

如果想手动安装 clawhub 上的 skills，具体步骤如下：

```
# 1. 安装 clawhub cli
npm i -g clawhub

# 2. 装完确定下是否可用：
clawhub --help

# 3. 进入 OpenClaw workspace
cd ~/.openclaw/workspace

# 4. 搜索 skill
clawhub search "你想要的功能关键词"

# 5. 安装 skill
clawhub install <skill-slug>

# 6. 检查是否识别到
openclaw skills list
openclaw skills check

# 7. 如需配置 API Key，则编辑配置文件
vi ~/.openclaw/openclaw.json

# 8. 重启 gateway
openclaw gateway restart

# 9. 看日志
openclaw logs --follow

# 10. 检查目前已经安装了哪些 skills
openclaw skills list --eligible
openclaw skills info <这里填 list 里显示的某个skills的名字>
```

1  
2  
3  
4  
5  
6  
7  
8  
9  
10  
11  
12  
13  
14  
15  
16  
17  
18  
19  
20  
21  
22  
23  
24  
25  
26  
27  
28  
29  
30  
31

如果完成以上安装后，agent 提示仍找不到对应 skills，可以通过和 agent 对话的方式让 openclaw 分析问题并完成安装：

![](https://qq-ai.cdn-go.cn/web/bot-docs/-/v1.51.0/assets/img/image44.944bed95.jpg)

#### 手动安装自己写的 Skills

安装自己写的 skills 最主要的就是把你的 skills 建一个文件夹放在 `~/.openclaw/workspace/skills/` 目录下。

这里提供了一个安装 my-demo-skill 的简单示例：

```
# 1. 创建 skills 目录，假设这里的 skills 叫 my-demo-skill
mkdir -p ~/.openclaw/workspace/skills/my-demo-skill

# 2. 写入 skills，或者把已经写好的 skills 放在对应目录下
cat > ~/.openclaw/workspace/skills/my-demo-skill/SKILL.md <<'EOF'
---
name: my_demo_skill
description: A simple custom skill for testing.
---
# My Demo Skill
当用户要求测试自定义 skill 时，优先遵循这里的说明。
触发示例：
- "调用 my demo skill"
行为：
- 回复："已命中 my_demo_skill"
EOF

# 3. 让 OpenClaw 重新发现这个 skill，可以通过对话让 agent "refresh skills"，或者直接重启 gateway
openclaw gateway restart
openclaw skills list
openclaw skills info my_demo_skill
```

1  
2  
3  
4  
5  
6  
7  
8  
9  
10  
11  
12  
13  
14  
15  
16  
17  
18  
19  
20  
21

通过对话验证 my-demo-skill 触发成功：

![](https://qq-ai.cdn-go.cn/web/bot-docs/-/v1.51.0/assets/img/image45.3ece749c.jpg)

## 常用(FAQ)指引（持续更新）

#### Openclaw 接入常见问题

* **Q：为什么一直输出"你好，我不能提供相关信息"**

  A：模型输入输出内容被安全审查，可以通过 `/new` 开启新对话，或者更换模型。
* **Q：为什么设置好qq机器人信息后，与机器人对话小灰条提示"我的'灵魂'不在线"等错误**

  A1：如果是第一次配置，OpenClaw 与机器人建立联系需要一定时间，可尝试重启几次 `openclaw gateway`。

  A2：如果原来已经有机器人，又重新更换配置了新的APPID，如果机器人无法回复：

  + 解决方式1：删除下面的文件然后重启：`~/.openclaw/qqbot/sessions/session-default.json`
  + 解决方式2：更新 qqbot 插件（见前文更新教程）

  A3：如果一直提示此错误，是因为机器人没有在线，检查机器人APPID和密钥配置是否正常。
* **Q：机器人已经被注销怎么办？**

  A：检查是否删除了机器人，如果删除了7天内可以前往[QQ开放平台  (opens new window)](https://q.qq.com/qqbot/openclaw/)进行恢复。

![](data:image/png;base64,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) ![](https://qq-ai.cdn-go.cn/web/bot-docs/-/v1.51.0/assets/img/image47.1f7ba3c6.png)

* **Q：为什么在群里面@机器人，遇到提示："该机器人当前服务状态异常，暂时无法回复消息"？**

  A：请升级最新版手机QQ，旧版本手机QQ仅支持个人用户私聊使用不支持群功能。

![](data:image/png;base64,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)

* **Q：创建的OpenClaw机器人是否支持加群？**

  A：QQ 机器人进群能力现已全面开放，群主可直接添加所创建的 QQ 机器人加入群聊 (升级最新版QQ)，并支持相关权限设置。
  接收全量消息能力：当群主设定允许该机器人接收群内全部消息时，机器人可接收到群内所有成员在群内的发言消息。
  主动推送消息能力：机器人主动在群聊内发言，如定时任务推送等。
  机器人撤回成员消息能力：当机器人被群主设置为群管理员时，可撤回成员发送的消息。
* **Q：机器人为什么回复"401 not authorized"**

  A：模型配置没有成功，请注意检查下模型 api key 配置，注意并不是 qqbot api secret 哦。
* **Q：机器人为什么回复"API rate limit reached. Please try again later."**

  A：模型调用频率太快了，请检查模型使用情况或更换模型。
* **Q：如何联系官方人员？**

  A：可加入讨论群、讨论频道或者添加机器人进行反馈，开发社区频道见本文右侧浮动的二维码。
* **Q：如何查询日志？**

  A：请登录OpenClaw运行的机器，使用终端输入 `openclaw logs --follow` 以显示实时日志。
* **Q：为什么OpenClaw机器人发不出图片？**

  A：可以发一张图片让机器人原样回给你，验证下是通道的问题，还是模型没有画图skills工具。如果是需要画图能力，需要自己配置画图skills，一般需要自己购买生图模型获得生图的api key。
* **Q：如果我从其他渠道的qqbot插件想升级到官方插件@tencent-connect/openclaw-qqbot，应该怎么操作？**

  A：升级方式参考本文里的【原生 OpenClaw 安装插件 QQBot 插件】这部分内容。
* **Q：升级 qqbot 插件时提示 Node 版本过低怎么办？**

  A：当终端提示 `openclaw: Node.js >=22.22.3 <23, >=24.15.0 <25, or >=25.9.0 is required` 时，说明当前 Node 版本不满足要求。去 [Node.js 下载页  (opens new window)](https://nodejs.org/zh-cn/download) 升级，或用 nvm：

  ```
  nvm install 26 && nvm use 26 && nvm alias default 26
  ```

  1

  ![](https://qq-ai.cdn-go.cn/web/bot-docs/-/v1.51.0/assets/img/image63.7ffebd4c.png)
* **Q：日志提示 `blocked c2c from <用户ID>: not in allowFrom`，私聊被拦截怎么办？**

  A：说明该用户未配置到私聊门控白名单。复制日志中的用户 ID，编辑 `openclaw.json`，加入 `qqbot.allowFrom`：

  ```
  "qqbot": {
      "allowFrom": [
          "<用户ID>"
      ]
  }
  ```

  1  
  2  
  3  
  4  
  5
* **Q：插件支持多账号多Agent配置，可以参考以下命令配置：**

```
# 添加账号
openclaw channels add --channel qqbot --account bota --token "appid:secret"

# 添加 Agent
openclaw agents add agentA --workspace ~/.openclaw/workspace-agentA --non-interactive

# 绑定路由
openclaw agents bind --agent agentA --bind qqbot:bota
```

1  
2  
3  
4  
5  
6  
7  
8

#### Hermes 接入常见问题

* **Q：配置流程没有设置到QQ Bot**

  + 需要按空格选中 QQ Bot，然后按回车进入到设置页面
  + 重新运行网关配置：

```
hermes gateway setup
```

1

* **Q：提示没有主Channel**

![](https://qq-ai.cdn-go.cn/web/bot-docs/-/v1.51.0/assets/img/image50.063f99b7.png)

* 解决方案：在给QQ机器人通道里，输入 sethome 设置通道

![](https://qq-ai.cdn-go.cn/web/bot-docs/-/v1.51.0/assets/img/image51.08374b01.png)

* **Q：如何查看日志**
* 使用 hermes 命令：

```
hermes logs --follow
```

1

* 日志路径：~/.hermes/logs/agent.log

```
cat ~/.hermes/logs/agent.log
```

1

* **Q：如何停止服务**

```
hermes gateway stop
```

1

* **Q：如何在前台启动**

```
hermes gateway run --verbose
```

1

## 安全使用须知

💡 QQ 机器人使用建议

建议您先用个人账号安全尝试，待后续安全隔离能力更为成熟，再考虑接入真实工作环境。若在使用过程中遭遇任何问题，或体验欠佳，请随时向我们反馈，我们始终致力于持续快速迭代优化！

为保障QQ Bot、Agent服务及用户信息的安全，避免出现安全隐患（如机器人被非法调用、信息泄露、功能异常），开发者及使用者需严格遵守以下安全使用须知，规范操作流程。

#### 1、凭证安全管理

* 核心凭证（AppID、AppSecret等）是QQ Bot与Agent服务关联的关键，请勿泄露给无关人员，包括截图、文字转发、口头等形式；
* 定期重置核心凭证，建议每3个月重置一次Key、AppSecret，若发现凭证泄露，需立即重置，并检查机器人是否存在非法调用记录；
* 凭证需妥善存储，建议存储在加密文档或专用密码管理工具中，避免存储在公共设备（如网吧电脑）中，防止被他人获取；
* 关联 Agent服务时，仅填写官方要求的凭证信息，切勿向第三方平台或个人提供凭证，避免被恶意利用。

#### 2、功能使用安全

* 禁止利用QQ Bot、Agent服务从事违规活动，包括但不限于发送违规信息、恶意骚扰他人、传播不良内容、非法收集用户信息等；
* 严格控制机器人调用权限，根据场景设置合理权限（如仅自己可调用、指定好友可调用），避免开放公共调用权限，防止被恶意滥用；
* 不安装来源不明第三方插件、SKills，建议下载官方或经过认证的插件、Skills，避免安装恶意程序；
* 定期检查机器人交互日志，若发现异常调用（如陌生IP调用、违规指令调用），需立即禁用机器人，排查安全隐患后再重新启用；
* 禁止修改机器人、插件、Skills核心代码，避免导致功能异常、安全漏洞，若需自定义功能，需通过官方提供自定义接口进行开发。

#### 3、环境安全管理

* 云部署端（如腾讯云Lighthouse）需定期更新系统版本、安装安全补丁，开启防火墙，禁止开放不必要的端口，防止被非法入侵；
* 电脑端安装客户端（如Workbuddy等），需从官方渠道下载，安装前进行病毒扫描，避免安装恶意软件；
* 保持网络环境安全，避免在公共Wi-Fi（如网吧、商场Wi-Fi）环境下配置QQ Bot、修改核心凭证，防止信息被窃取；
* 定期备份机器人配置、交互日志、Skills配置，若出现 QQ 机器人崩溃、数据丢失等情况，可快速恢复，减少损失。

#### 4、应急处理规范

* 若发现机器人被非法调用、凭证泄露，立即采取以下措施：① 重置核心凭证 ② 禁用机器人 ③ 查看交互日志，排查非法调用来源；
* 若机器人出现功能异常、崩溃等情况，先检查网络状态、Agent服务状态、插件，若无法解决，导出交互日志，联系官方客服排查；
* 若收到 QQ开放平台安全提醒（如违规使用警告），需在规定时间内整改，整改完成后提交审核，避免机器人被封禁；
* 若发现第三方插件、Skills存在安全隐患（如恶意收集信息、违规调用功能），立即卸载该插件、Skills，并向 QQ开放平台反馈。

## 插件更新日志

最新插件更新日志：[openclaw-qqbot 插件更新日志  (opens new window)](https://github.com/tencent-connect/openclaw-qqbot)

> ⚠️ **OpenClaw 2026.5.2 版本插件加载变更说明**
>
> 各位开发者，OpenClaw 2026.5.2 版本起，所有插件改为动态下载方式。升级后内置版 QQ 插件需重新安装才能使用。
>
> **安装方式（二选一）**
>
> 方式一：onboard 引导绑定
>
> ```
> openclaw onboard
> ```
>
> 1
>
> 方式二：手动安装
>
> ```
> openclaw plugins install @tencent-connect/openclaw-qqbot@latest
> ```
>
> 1
>
> **说明：**
>
> * 使用独立版qqbot插件（openclaw-qqbot）不受影响
> * 低版本用户无需操作，升级到 2026.5.2 后才需要重新安装插件

#### [2.0.3] - 2026-08-25

**修复**

* 修复 `/bot-version` 指令仍返回旧 GitHub 仓库地址的问题。
* 修复 `/bot-upgrade` 升级指引链接。

#### [2.0.1] - 2026-08-13

> ⚠️ **OpenClaw 2026.7.1-2 版本后的 API 兼容性变更**：`deps.runtime.channel.reply.formatInboundEnvelope` 已替换为 `deps.runtime.channel.reply.formatAgentEnvelope`。内置版或 < 2.0.1 的独立版插件在高于 2026.7.1-2 的 OpenClaw 环境下处理消息会报错，请升级插件到 2.0.1 及以上版本（升级方式见前文「OpenClaw 接入 QQ Bot」章节）。

**改进**

* 优化消息调度流程，提升调度稳定性与异常处理能力。
* 放宽运行时能力校验，增强对不同 OpenClaw 版本的兼容性（Runtime Adapter 自动适配 `formatInboundEnvelope` / `formatAgentEnvelope` 新旧 API）。

**修复**

* 修复 `/bot-upgrade` 升级指引链接。

#### [2.0.0] - 2026-07-13

**新增**

* 模块化分层架构：代码重构为 12 个子模块（adapter / dispatch / gateway / middleware / outbound / transport 等），提升可维护性和扩展性。
* Runtime Adapter：新增运行时适配层，支持多版本 OpenClaw SDK 自动适配，兼容低版本 OpenClaw。
* 出站流水线：统一出站分发管道（TTS 语音 → 媒体 → 文本 debounce），新增流式控制器、回复限速、出站文本清理（剥离 thinking 标签）。
* 中间件层：新增访问控制、附件处理、策略注入三个中间件，支持灵活编排。
  新增斜杠指令：/bot-pairing（QR 码配对）。

**变更**

* 构建方式改为 tsup 预编译（dist/index.cjs），提升加载速度。
* qqbot\_channel\_api 工具重命名为 qqbot\_platform\_api。
* 依赖升级：@tencent-connect/qqbot-connector 1.2.0，新增 @tencent-connect/qqbot-nodejs ^1.0.3。

**改进**

* 启动时 runtime contract 预检，提前发现 API 缺失。
* 统一日志体系（PluginLogger），支持前缀分级。
* 新增 Markdown 表格分块和文本清理单元测试。

#### [1.7.2] - 2026-06-05

**新增**

* Webhook 传输模式：新增 HTTP 回调入站方式，与 WebSocket 并列为两种可选传输模式。支持 Ed25519 签名鉴权，多账户场景下基于签名自动路由到对应账户。
* 群聊 @触发规则灵活配置：新增账户级 defaultRequireMention 字段，形成「具体群 > 通配符 \* > 账户级 > 默认值」四级优先级链，可针对不同群设置仅@回复或自主发言。
* /bot-group-allways 指令：运行时动态切换群响应模式（on / off），修改即时持久化到 openclaw.json，无需重启网关。

#### [1.7.1] - 2026-04-10

**修复**

升级脚本适配OpenClaw 2026.4.9版本：

* 修复独立版插件安装失败问题。
* 修复独立版与融合版兼容问题。
* 新增通道配置自动修复（additional properties 校验错误）。

> ⚠️ **OpenClaw 2026.4.5 注意事项**
>
> OpenClaw 2026.4.5 对通道配置引入了严格的合法性校验，流式输出、群聊等独立插件扩展的新增的配置字段会被判定为非法属性，导致 gateway 无法启动。升级脚本已自动备份原配置并移除不被识别的字段以恢复启动。如需使用流式输出、群聊等独立插件专属能力，建议将 OpenClaw 降级到 2026.4.2 及以下版本。

#### [1.7.1] - 2026-04-03

**新增**

* 命令执行审批：AI 执行命令前通过 QQ 消息发送带按钮（✅ 允许一次 / ⭐ 始终允许 / ❌ 拒绝）的审批请求，用户点击按钮即可完成审批。
* `/bot-approve` 指令：新增审批配置管理指令，支持 `on`（打开白名单模式审批）、`off`（关闭审批）、`always`（严格模式）、`reset`（恢复默认）、`status`（查看配置）。

#### [1.7.0] - 2026-04-02

**新增：**

* 消息引用优化：支持解析 QQ 消息事件中新增的引用消息字段，换设备也支持引用，使 AI 能够感知用户在回复哪条消息，从而在对话中准确理解引用上下文、实现更连贯的回复。
* qqbot-upgrade Skill：新增插件升级引导 Skill，支持自然语言触发版本更新；优化 Skill 升级交互体验。

**修复：**

* Windows 文件路径编码异常：修复 Windows 下路径编码异常导致文件无法正常发送的问题。

**变更：**

* 升级脚本重构 v4：重构降级架构，兼容OpenClaw 2026.3.31版本，提升升级流程的稳定性与兼容性。

> ⚠️ **特别注意：OpenClaw 2026.3.31 内置插件冲突**
>
> OpenClaw 于 2026.3.31 版本起已内置 QQ Bot 插件。若直接将 OpenClaw 升级到最新版，可能与独立插件产生冲突，导致新增功能不可用。
>
> **解决方案一**：使用升级脚本更新本插件到最新版（推荐）
>
> ```
> curl -fsSL https://raw.githubusercontent.com/tencent-connect/openclaw-qqbot/main/scripts/upgrade-via-npm.sh | bash
> ```
>
> 1
>
> **解决方案二**：通过配置禁用内置版本
>
> ```
> openclaw config set plugins.entries.qqbot.enabled false
> ```
>
> 1

#### [1.6.7] - 2026-03-30

* 多账户提醒投递失败：修复 cron 任务 delivery 缺少 accountId，导致多账户场景下提醒消息无法通过正确的机器人账户发送。
* 升级脚本与 `/bot-upgrade` 改进：完善 `--version` 参数解析逻辑，优化版本检查流程；升级脚本（npm/source）增强兼容性。
* postinstall-link-sdk 脚本优化：改进安装后 SDK 链接脚本的健壮性。

升级方式：

```
curl -fsSL https://raw.githubusercontent.com/tencent-connect/openclaw-qqbot/main/scripts/upgrade-via-npm.sh | bash
```

1

> ⚠️ v1.6.6 及以下版本暂不支持通过 `/bot-upgrade` 执行热更新，请使用上述命令进行升级。

#### [1.6.6] - 2026-03-26

**新增：**

* 大文件分片上传：新增 chunked-upload.ts 模块，支持对大文件自动分片并行上传，包含分片级重试、进度回调和超时控制。同时支持 C2C 和群聊场景。
* `/bot-clear-storage` 指令：新增存储清理指令，可清理插件本地缓存数据。
* 文件下载 SSRF 防护：新增 ssrf-guard.ts 模块，下载远程文件前对 URL 做 DNS 解析并校验 IP，拒绝内网/保留网段地址，防止模型输出的恶意链接触达内网服务。

**变更：**

* 下载目录按账户/对话隔离：附件下载路径从统一的 `~/.openclaw/media/qqbot/downloads/` 改为 `downloads/{appId}/{peerId}/`，按账户和对话隔离，避免多账户文件互相覆盖。
* 附件下载失败提示优化：下载失败时区分"超时"和"失败"，给模型更明确的上下文提示。

#### [1.6.5] - 2026-03-24

OpenClaw 3.23 兼容适配

本版本对所有升级路径进行了 3.23+ 适配：

* CLI 命令前配置暂存/恢复：upgrade-via-npm.sh 和 upgrade-via-source.sh 在执行任何 openclaw CLI 命令前临时移除 channels.qqbot，完成后恢复。
* 安装前预停 Gateway：upgrade-via-source.sh 在 plugins install 前先停止 gateway，防止 chokidar 在配置中间状态时触发 restart。

**修复：**

* 启动问候 marker 路径：修复 marker 目录使用 $CMD 变量替代硬编码路径，支持多 CLI 环境。

**变更：**

* 静默非升级启动问候：启动问候仅在 `/bot-upgrade` 热更新触发时发送，常规 gateway 重启不再发送，减少消息干扰。

#### [1.6.4] - 2026-03-20

**新增：**

* 一键热更新指令 `/bot-upgrade`：在私聊中直接完成版本升级，无需登录服务器。支持 `--latest`（升级到最新）、`--version X`（指定版本）、`--force`（强制重装）参数。升级前自动校验版本是否存在于 npm。
* 频道 API 代理工具 `qqbot_channel_api`：AI 可直接调用 QQ 开放平台频道 HTTP 接口，自动 Token 鉴权，内置 SSRF 防护。
* 凭证备份保护：新增 credential-backup.ts 模块，热更新前自动备份 appId/clientSecret 到独立文件。
* 指令用法查询：所有斜杠指令支持 `?` 后缀查看详细用法（如 `/bot-upgrade ?`）。

#### [1.6.3] - 2026-03-18

**变更：**

* 版本检查改用 HTTPS 原生请求 + 多 registry 兜底：支持 npmjs.org → npmmirror.com 自动降级，解决国内网络环境下版本检查失败的问题。
* 升级脚本多 registry 兜底：upgrade-via-npm.sh 现在依次尝试 npmjs.org → npmmirror.com → 默认 registry。

#### [1.6.2] - 2026-03-18

**变更：**

* Markdown 感知文本分块：使用 SDK 内置 chunkMarkdownText 替代自定义分块函数，支持代码块自动关闭/重开、括号感知等。
* 启用块流式（blockStreaming）：设置 `blockStreaming: true`，框架收集流式响应后通过 deliver 回调统一发送。
* 降低文本分块上限：textChunkLimit 从 20000 调整为 5000，提升消息可读性。
* 静默媒体发送错误：图片/语音/视频/文件发送失败时仅写日志，不再向用户展示错误提示。

#### [1.6.0] - 2026-03-16

**新增：**

* 斜杠指令体系：新增 `/bot-ping`、`/bot-version`、`/bot-help`、`/bot-upgrade`、`/bot-logs` 五个插件级指令。
* 版本检查：后台定时检查 npm 最新版本，`/bot-version` 展示更新状态，`/bot-upgrade` 提供升级指引。
* 启动问候语：区分首次安装与普通重启，发送不同问候语。
* 日志下载：`/bot-logs` 打包最近 2000 行日志发送文件给用户。

**变更：**

* 统一富媒体标签：将 `<qqimg>`、`<qqvoice>`、`<qqfile>`、`<qqvideo>` 统一为 `<qqmedia>` 标签，系统根据文件扩展名自动识别媒体类型。

#### [1.5.2] - 2026-03-05

**新增：**

* 语音/文件发送能力，支持 TTS 文字转语音。
* 富媒体增强：上传缓存、视频支持、失败自动重试。
* 默认启用 Markdown 消息格式。
* 独立升级脚本，支持用户选择前台/后台启动。