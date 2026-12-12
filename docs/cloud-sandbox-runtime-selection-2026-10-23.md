# 云端沙箱运行时升级：选型重评与 Docker + gVisor 定案

日期：2026-10-23（初稿）；**2026-12-13 重评定案并落地一期代码与四环部署配置**（默认关闭，保持 `runc` 不变，待独立 Linux 宿主跑完 `runsc` 验收矩阵后灰度切换）。

## 2026-12-13 重评结论（选定单一方向）

**最终定案：唯一采用 `Docker + gVisor (runsc)` 路线，明确否决/冻结 Cloud Hypervisor VM 路线。**

### 为什么重新评估后只保留一条路

对照 Cortex 真实生产约束（单机自托管 2 核 3.5 GB 云 ECS，与多套服务混跑、**不提供嵌套虚拟化 `/dev/kvm`**、工作区基于 Docker 卷、网络出口走 `cortex-egress-proxy` + Docker `internal` 网段）把三条候选再拉平比一遍：

| 候选 | 内核隔离边界 | 是否需要 `/dev/kvm` | 复用现有 `DockerRunner` / 卷 / `egress-proxy` | 单机小规格 ECS 可行性 | 结论 |
|---|---|---|---|---|---|
| `Docker + runc`（现状） | 共享宿主内核（cap_drop + seccomp + internal net） | 不需要 | 100% 现状 | 极高（基线） | 保留为默认回退与开发基线 |
| **`Docker + gVisor (runsc)`** | **用户态 Sentry 拦截 syscall，缩窄宿主内核攻击面** | **不需要（可用 `systrap` 平台）** | **100% 复用现有镜像、卷、快照、代理与控制面** | **高（按特性开关灰度，零架构分叉）** | **✓ 唯一目标升级方向** |
| `Cloud Hypervisor / Firecracker VM` | 独立 guest kernel（硬件虚拟化强隔离） | **硬依赖 KVM（裸金属或支持嵌套虚拟化云主机）** | 0%（需重写网络、virtio-fs 存储、guest agent、OOM 归因、镜像/内核分发） | **不可行**（当前生产 ECS 无 KVM，维护成本与单机自托管定位严重不匹配） | **✗ 否决/冻结** |

**核心取舍说明**：
1. 此前「一期 gVisor + 二期 Cloud Hypervisor」把两条量级完全不同的路线捆在一起，给读文档的人留了一个「以后还要重写一整套 VM runner」的幽灵待办。
2. `gVisor` 的 `systrap` 平台在无 KVM 的普通 Linux 云主机上即可直接跑起来，且不引入第二套镜像格式、第二套网络模型、第二套 `cortex-local` 编排协议；改造成本集中在 `DockerRunner` 的 `runtime` 字段、缓存键维度和启动探测，几十行到两百行代码即可闭环。
3. 只有当 Cortex 未来真的演化为**多租户公有云 SaaS** 并迁移到**裸金属 / KVM 宿主集群**时，才需要另开新提案重新立项 VM 方案——本仓库当前路线图不再为 Cloud Hypervisor 预留抽象或排期。

## 实施方案（Docker + gVisor）

保留 `cortex-local` 作为桌面与云端唯一的 agent loop，只把 `DockerRunner` 创建执行容器时的 OCI runtime 通过特性开关切到 `runsc`：

- 通过显式部署变量接入（默认空 = 保持 `runc`），不修改宿主 Docker daemon 的 `default-runtime`。
- `runsc` 仅用于执行容器；`setup / commit` 路径独立配置（`CORTEX_SANDBOX_SETUP_RUNTIME`），避免构建期 syscall 差异拖慢或阻塞提交。
- gVisor 不自动解决 Docker socket、网络 allowlist 和凭据边界，现有 `cortex-egress-proxy` 与短生命周期委托令牌契约全部保持不变。

相关调研证据见
[cloud-sandbox-agent-research-2026-10-23.md](cloud-sandbox-agent-research-2026-10-23.md)。

## 不变式

无论使用 runc、runsc 还是 VM，以下契约保持一致：

1. 浏览器、CLI 与桌面端继续通过 cortex-agentd 访问同一个 `cortex-local`。
2. owner/project 决定工作区复用范围；不得把共享项目无声改成每会话一份文件。
3. 执行环境不获得宿主 Docker socket、宿主根目录或长期模型密钥。
4. 委托令牌、平台管理凭据与 agent 调用凭据分层，不能混成一把全权密钥。
5. 网络必须分别验证：公网出口、metadata/私网、回调、沙箱之间互通。
6. 容器或者 VM “已创建”不等于任务正在运行；执行状态必须单独表达。
7. 副作用不能默认重放。恢复时要区分已完成、可安全重试和结果未知。

## 一期：Docker + gVisor

### 目标

用 gVisor 的 OCI runtime 缩小执行容器直接接触宿主内核的范围，同时保持
现有 DockerRunner、镜像、卷、快照与 HTTP/SSE 协议可用。

一期先解决“能否兼容并可靠运行”，不在生产节点上直接切换默认 runtime。

### 宿主前置

- 使用独立 Linux/KVM 验证环境，固定 `runsc` 版本与校验值。
- Docker daemon 注册两个非默认 runtime：
  - `runsc`：运行正式沙箱工作负载；
  - `runsc-commit`：仅用于 setup 与可写 rootfs 的镜像提交路径。
- 不修改 daemon 的 `default-runtime`，避免未声明的容器被静默换底座。
- 在启用前探测 runtime 是否存在、Docker API 是否接受 `HostConfig.runtime`，
  并把结果明确暴露到启动诊断和运维文档。

### 配置改动

- `deploy/docker-compose.yml`：向 agentd 传入受信任的 runtime 配置。
- `deploy/.env.example`、`ansible/templates/env.j2`、
  `ansible/group_vars/cortex_nodes.yml` 与相关变量边界检查：同步新增配置，
  默认空值保持旧行为。
- 初始变量名可采用：
  - `CORTEX_SANDBOX_RUNTIME`
  - `CORTEX_SANDBOX_SETUP_RUNTIME`
- 配置值只能来自部署侧，不能由会话请求、模型或工作区内容覆盖。

### 代码改动

- `crates/cortex-agentd/src/runner.rs`
  - 在动态创建的执行容器规格中设置 runtime。
  - setup/commit 路径使用独立 runtime。
  - `ensure` 的复用判断加入 runtime；令牌、镜像和 runtime 任一不匹配都必须
    重建，不能复用语义不同的容器。
  - `spec_hash` 与镜像标签加入 runtime 维度，避免 runc 和 runsc 共用不可混用
    的缓存或 committed image。
- `crates/cortex-agentd/src/main.rs`
  - 解析受信任环境变量并加入启动诊断。
  - runtime 明确启用但不可用时拒绝创建沙箱；未启用时保持原行为。
- `crates/cortex-agentd/src/sandbox_proxy.rs`
  - 保持现有认证代理、头部剥离和 SSE 语义；只有运行时标签确实需要时才扩展。
- `crates/cortex-agentd/src/state.rs` 与路由层
  - 不改变 scope、owner、project、委托令牌和 ACL 判据。

### 一期验收

必须在真实端到端链路通过，不以单元测试替代：

- 新 scope 能用 runsc 启动容器，容器内 `cortex-local` 完成一轮真实对话与工具调用。
- Rust、Node、Python、Git、PTY、MCP stdio 子进程与现有内层 Linux 沙箱策略
  逐项验证。
- 工作区导入、导出、快照与卷复用保持现有语义。
- 浏览器断线重连、取消、超时、OOM 和 agentd 重启均有明确终态。
- runsc 回退到 runc 时，工作区文件与会话数据不损坏；镜像/runtime 缓存不串用。
- 从执行容器内验证公网出口、metadata/私网、控制面回调和沙箱互通边界。
- 跨 owner/project 的读写、attach 和委托凭据仍被拒绝。

### 发布与回滚

- 一期由显式特性开关启用，默认关闭。
- 先在隔离环境验收，再灰度到一台非关键生产宿主。
- 回滚只切回 runc，不改数据库 schema 和工作区格式。
- 回滚后应保留原 committed image；不同 runtime 的缓存必须可独立清理。

## 否决项：Cloud Hypervisor VM runner（2026-12-13 归档不做）

此前方案预留的「二期 Cloud Hypervisor VM runner」在本轮重评中明确**否决并从排期移除**：

- **硬件前提不成立**：当前单机自托管 ECS 无 `/dev/kvm`，强上 VM 等于先换硬件形态（裸金属/嵌套虚拟化集群）。
- **双轨运维成本过高**：VM 无法复用 Docker `internal` bridge 与现有卷/快照体系，需要另建 virtio-fs 存储、虚拟网络、guest kernel/rootfs 分发与 guest agent 通道，明显超出单机自托管产品的复杂度预算。
- **重开条件**：仅当未来真的转向多租户公有云 SaaS 且具备 KVM 裸金属节点池时，再单独开新 RFC 评估，不在当前 `DockerRunner` 上预留 VM 抽象层。

## 暂不承诺

- 不承诺跨任意后端的 exactly-once 工具执行。
- 不把 gVisor 当成网络、凭据和 Docker 管理权限问题的替代品。
- 不在共享生产节点上直接安装或切换新 runtime（先在独立 Linux 宿主走完验收矩阵）。
- 不因引入新 runtime 再复制一套 agent loop。

## 执行顺序（Docker + gVisor）

1. ~~固化配置变量（`CORTEX_SANDBOX_RUNTIME` / `CORTEX_SANDBOX_SETUP_RUNTIME`）、启动期 daemon runtime 探测诊断（未注册直接拒绝启动，绝不静默降回 `runc`）与 compose/ansible 四环配置~~ —— **✅ 2026-12-13 已落地**。
2. ~~实现 `DockerRunner` 的 `runtime` / `setup_runtime` 字段、`cortex.sandbox.runtime` 标签、`spec_hash_for_runtime` 镜像缓存键维度、`setup_spec` 独立 runtime 路径以及 `ensure` 容器 runtime 匹配重建~~ —— **✅ 2026-12-13 已落地**。
3. 在独立 Linux 宿主安装并注册 `runsc` / `runsc-commit`（固定版本 + `systrap` 平台验证），完成兼容性、安全边界（公网/私网/metadata/跨 scope）与回滚到 `runc` 验收矩阵。
4. 通过 `ansible/group_vars/cortex_nodes.yml` 开关灰度启用 `runsc`，记录冷/热启动、内存占用、失败率与回滚数据后再决定是否默认开启。
