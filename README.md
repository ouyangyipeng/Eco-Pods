# Eco-Pods

Eco-Pods 在 Linux 微型虚拟机里运行不可信脚本。脚本只收到宿主明确提供的输入。它结束后，宿主只取回一个指定文件，并记录运行编号、脚本摘要、输入来源和输出摘要。接下来谁可以接收这份文件，由各接收方的规则和实际签收记录决定。

例如，Agent 生成了一份新版预订 API 规范。文档目录可以保存它，旧客户端却因为新增必填字段而无法继续发送原来的请求。镜像库可以从文档目录接收这份规范，但必须先看到目录对同一次导出的签名回执。

这个实验借用了生态学里的交互移植方法。把参照版本和沙箱输出分别放到每个接收方的条件下检验，再比较同一份文件在不同环境的结果。检查结果决定可以往哪里送，签名回执记录文件实际到了哪里。[交互移植实验，Ågren 与 Schemske，2012](https://doi.org/10.1111/j.1469-8137.2012.04112.x)

## 跑一个真实作业

需要 Rust 1.89 或更新版本、C 编译器和 OpenShell v0.1.10。先按[运行手册](runtime/README.md)启动专用本地网关，并在当前终端设置其客户端环境。以下命令从项目根目录运行。

```sh
cargo build --release --locked
ep=./target/release/ecopods
api=examples/workflows/api
state=.ecopods/booking

"$ep" install "$api/workflow.json" --state "$state"
"$ep" run "$api/producer.sh" --state "$state" --id booking-v2 \
  --input "reservation.fields=$api/reservation-v2.fields"
```

沙箱内的脚本读取字段清单，生成真实的 `api.json`。宿主对同一份输出执行各方登记的检查。下面的两个命令可以直接用作 CI 的契约检查。`catalog` 通过，`clients` 返回非零退出码，并指出旧请求缺少 `cost_center`。实际交付时还会核对接收方的开放状态、转交路径和剩余额度。

```sh
"$ep" gate booking-v2 --to catalog --state "$state"
"$ep" gate booking-v2 --to clients --state "$state" --json
```

## 交付和读取

```sh
"$ep" deliver booking-v2 --to catalog --op catalog-booking --state "$state"
"$ep" deliver booking-v2 --to mirror --from catalog/1 --op mirror-booking --state "$state"
"$ep" read mirror/1 --out received-api.json --state "$state"
"$ep" explain booking-v2 --output inspection.html --state "$state"
```

以上序号适用于新建的状态目录。已有数据时，请使用上一步返回的 `body.effect_id`。浏览器打开 `inspection.html` 可查看每个接收方的判定、允许的路径和签名回执。接收器把**实际文件字节**与回执写入自己的 SQLite 事务。`read` 从签收方的存储读取，`--out` 要求使用新的目标文件。相同交付重试会返回原回执。

## 接自己的项目

1. 在项目中写一份工作流 JSON。声明输入文件名、允许导出的唯一文件名、每笔来源最多允许的接收次数、可直接接收的节点，以及哪些节点可以转交给谁。接收方用一份已知正确的参照和独立检查约束输出。[配置格式和示例](examples/workflows/api/README.md)
2. 作业通过 `ECOPODS_INPUT_DIR` 读取声明的文件，把结果写入 `ECOPODS_OUTPUT_DIR` 下约定的位置。执行器每次创建新的无发布凭据沙箱。当前运行器支持最多 16 份输入，输入总量及单个导出文件均最多 1 MiB。
3. 以唯一的 `--id` 运行。相同请求重试会复用已捕获的输出。两次不同的授权运行即使生成完全相同的字节，也保留不同的来源。若下一个作业要读取前一个接收方的文件，可用 `--from 输入名=接收方/序号` 替代对应的 `--input`。宿主核验受端存储与回执，并让新导出继承原来源的额度。
4. 用 `gate` 检查指定接收方。用 `deliver` 执行交付，用 `read` 独立读取接收方保存的原件。改变已安装的工作流时，使用新的状态目录；原目录保留历史授权与回执。

可以用上例验证一次跨作业传递。在同一状态目录中，下面的第二个作业读取镜像签收的原件并原样导出。它有自己的运行编号和微虚机，内容摘要与上游相同。`explain` 会显示输入来自 `mirror/1`，并显示原入口的两份额度已经用完。

```sh
relay=$(mktemp)
printf '%s\n' 'cp "$ECOPODS_INPUT_DIR/reservation.fields" "$ECOPODS_OUTPUT_DIR/api.json"' > "$relay"
"$ep" run "$relay" --id relay --from reservation.fields=mirror/1 --state "$state"
"$ep" explain relay --state "$state" --json
```

运行时是单租户的。宿主账户、已登记的接收程序和信任根必须可信。宿主用 `--input` 授权新的外部输入，用 `--from` 接续同一工作流内的已签收输入；Agent 作业本身无法签发这两类请求。沙箱可以取回任意文件字节，当前自定义接收方检验 JSON，其他格式会被暂缓。工作流文件不能添加宿主命令、网络权限或客体挂载。接收器是独立的本地进程，每个接收器都有自己的持久存储；签收后可从中读回原件。

内置构建示例也可用 `ecopods demo --backend declarative --state .ecopods/demo` 离线体验。它解释有界的 JSON 操作清单。实际脚本和补丁使用 Linux MicroVM。原有构建归档、双签发布、暂停、恢复与对账命令见[操作手册](docs/protocol.md)。[Apache License 2.0](LICENSE)。
