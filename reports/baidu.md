# 百度搜索结果检索报告

- 任务：task-2「检索百度搜索结果并输出报告」
- 执行人：baidu-searcher
- 执行时间：2026-12-02 17:34 (Asia/Taipei)
- 结论速览：**两条通道均不可用，未取得任何百度搜索结果。本报告不含任何搜索条目、标题或链接，因为一条都没有拿到。**

---

## 一、尝试清单

| 序号 | 工具 | 参数 | 结果 |
| --- | --- | --- | --- |
| 1 | `web_search` | `queries: ["百度"]` | 失败（缺 API key） |
| 2 | `web_fetch` | `https://www.baidu.com` | 失败（非公网 IP） |
| 3 | `web_fetch` | `https://www.baidu.com/s?wd=test` | 失败（非公网 IP） |
| 4 | `web_fetch`（对照组） | `https://example.com` | 失败（非公网 IP） |
| 5 | `pwsh` | `Resolve-DnsName www.baidu.com / example.com` | 失败（进程初始化失败） |

共 5 次调用，无一次返回有效网页内容。按任务约束，未对同一目标重复重试超过 3 次。

---

## 二、每次调用的原始返回内容

### 1. web_search（查询词 "百度"）

原始错误原文：

```
Error: DeepSeek search has no API key for "DEEPSEEK_API_KEY"; store it through the credentials service (the web Models page writes it), export it in the launching environment, or set a literal "apiKey" in the web-search-deepseek config; a conversation using a DeepSeek Account model searches with the account sign-in instead
```

解析：搜索工具后端（DeepSeek search）未配置凭据，属**工具未配置**，与百度无关。

### 2. web_fetch — https://www.baidu.com

原始错误原文：

```
Error: URL hostname "www.baidu.com" resolves to a non-public IP address
```

### 3. web_fetch — https://www.baidu.com/s?wd=test

原始错误原文：

```
Error: URL hostname "www.baidu.com" resolves to a non-public IP address
```

### 4. web_fetch — https://example.com（对照组，用于定位故障范围）

原始错误原文：

```
Error: URL hostname "example.com" resolves to a non-public IP address
```

解析：对照组同样报"非公网 IP"。example.com 是稳定公网域名，若只有百度失败可判定为百度侧问题；**两者报错完全一致，说明失败点在抓取工具自身的域名解析/出口校验环节，而非百度站点**。抓取器把任意域名都解析成了非公网地址（典型成因：本地 DNS 被劫持或指向内网、系统挂了 HTTP(S) 代理、容器/沙箱网络命名空间隔离）。

### 5. pwsh — DNS 诊断

原始返回：

```
(no output)
[exit code: 3221225794]
```

解析：退出码 3221225794 = `0xC0000142`（`STATUS_DLL_INIT_FAILED`）。进程连 DLL 初始化都没完成，属**shell 运行时故障**，不是脚本报错，因此拿不到任何 stdout。这与本次 web_fetch 的异常可能同源（环境级损坏），但当前证据不足以确认二者因果。

---

## 三、结论（按要求四选一，逐项判定）

| 判定项 | 是否成立 | 依据 |
| --- | --- | --- |
| 站点不可达（百度挂了） | **否** | 对照组 example.com 报同样的"非公网 IP"，无法归因于百度 |
| 工具未配置 | **部分成立** | `web_search` 明确报缺 `DEEPSEEK_API_KEY`，属确凿的未配置 |
| 被拦截 / 网络层异常 | **成立（主因）** | `web_fetch` 对所有域名统一返回 "resolves to a non-public IP address"，属抓取器解析/出口被劫持或代理化 |
| 成功 | **否** | 无任何一次调用返回有效内容 |

**总判定：本次未获得任何百度搜索结果。直接原因有两条且相互独立——(a) 搜索 API 未配置凭据；(b) 网页抓取通道的域名解析异常，对全部域名（含对照组）都判定为非公网地址。其中 (b) 为环境级故障，不是百度单站不可达，也不是百度反爬拦截（未触及 HTTP 层，请求根本没发出去）。**

需要强调：由于请求从未真正到达百度，**本报告不能对"百度是否可访问""百度是否拦截爬虫"下任何结论**。目前只能证明本机环境的出网链路是坏的。

---

## 四、后续建议

1. **先修环境，再谈检索**。当前任何联网取证都不可信。优先排查本机 DNS 与代理：
   - 检查系统代理设置、`HTTP_PROXY` / `HTTPS_PROXY` / `ALL_PROXY` 环境变量是否指向内网地址；
   - 检查 `hosts` 文件是否被写入 `www.baidu.com` 等域名的内网映射；
   - 用 `nslookup www.baidu.com 8.8.8.8` 与默认 DNS 对比，确认是否被劫持。
2. **修复 pwsh**：`0xC0000142` 通常是运行时/依赖 DLL 损坏或 PATH 污染，建议重装或修复 shell 运行环境；在 shell 恢复前，本地命令类诊断一律不可用。
3. **配置搜索凭据**：为 `web-search-deepseek` 写入 `DEEPSEEK_API_KEY`（凭据服务或启动环境变量），否则 `web_search` 永久不可用。
4. **换一条取证通道**：环境修好后，若需绕开抓取器的非公网 IP 校验，可改用带真实出口的浏览器通道（如 ego-browser 技能）实际打开 `https://www.baidu.com/s?wd=<关键词>` 并截图取证；截图/HTML 落地后再提炼结果，仍不得凭记忆补写条目。
5. **不要基于本报告编造结果**：下游如需百度搜索内容，必须等通道恢复后重新执行 task-2 并产出真实数据。
