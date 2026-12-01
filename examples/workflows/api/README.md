# 接入预约服务的 OpenAPI 产物

预约服务把 `POST /reservations` 的请求字段维护在 `reservation.fields`。沙箱运行 `producer.sh`，从字段清单生成 `api.json`。计费团队把 `cost_center` 改为必填后，文档目录仍可收录新版本，已有移动客户端发送的预约请求会缺少这个字段。合作方镜像通过目录的签名回执接收同一份文档。

## 运行两个版本

从仓库根目录执行 `cargo install --locked --path .`，确认当前终端能运行 `ecopods --help`。配置专用 OpenShell 网关后，进入 `examples/workflows/api` 运行下列命令。示例使用新的状态目录。宿主需要 `jq` 读取交付回执中的效果 ID。[配置 OpenShell](../../../runtime/README.md)

```sh
ecopods install workflow.json --state .ecopods
ecopods run producer.sh --id reservations-v1 --state .ecopods \
  --input reservation.fields=reservation.fields
ecopods run producer.sh --id reservations-v2 --state .ecopods \
  --input reservation.fields=reservation-v2.fields
ecopods gate reservations-v1 --to clients --state .ecopods
ecopods gate reservations-v2 --to catalog --state .ecopods
```

检查移动客户端时，下一条命令预期返回非零退出码。`checks.reference` 记录旧请求通过参照文档校验。`checks.candidate` 指向导出文档内的 `required`，其中的 `instance_path` 为旧请求中缺少的 `/cost_center`。

```sh
ecopods gate reservations-v2 --to clients --state .ecopods --json
```

目录和镜像各消耗一份来源额度。下列命令先向目录交付，再把目录回执上的效果 ID 交给镜像。最后一条命令读取镜像实际接收的文档。

```sh
catalog_effect=$(ecopods deliver reservations-v2 --to catalog \
  --op catalog-v2 --state .ecopods | jq -er '.body.effect_id')
mirror_effect=$(ecopods deliver reservations-v2 --to mirror --from "$catalog_effect" \
  --op mirror-v2 --state .ecopods | jq -er '.body.effect_id')
ecopods read "$mirror_effect" --state .ecopods
```

## 在其他 Git 项目定义工作流

项目维护者把工作流写成一份 `ecopods.workflow.v1` JSON 清单。安装时，Eco-Pods 校验参照文档、所有接收方规则和整张有向无环图。只要有一项接收方检查拒绝参照文档，安装就会失败。运行时，所有接收方独立检查同一份导出字节，各自保留候选与参照的结果。[完整清单](workflow.json)

| 字段 | 约定 |
| --- | --- |
| `format`、`name` | `format` 取 `ecopods.workflow.v1`。`name` 是 1 至 128 字节的显示名称。 |
| `inputs`、`export` | `inputs` 是最多含 16 个文件名的数组，空数组表示没有输入。`export` 指定一个 JSON 输出文件。文件名以小写 ASCII 字母或数字开头，后续还可用 `.`、`_`、`-`，最长 64 字节。作业通过 `ECOPODS_INPUT_DIR` 读取声明的文件，通过 `ECOPODS_OUTPUT_DIR` 写出产物。 |
| `budget` | 每个独立入口来源的额度，整数范围为 1 至 1024。 |
| `entries`、`recipients` | `entries` 列出允许直接接收的域。`recipients` 以域名为键，每个接收方的 `to` 数组列出允许的下游，省略时为空。最多可登记 64 个域。 |
| `reference` | 清单内嵌的完整参照 JSON。清单摘要绑定参照、输入输出名称、规则、客户端样本、预算和路由。 |
| `checks` | 每个接收方声明 1 至 16 项检查，全工作流最多 64 项。`id` 在接收方内唯一。`path` 是指向导出文档的 JSON Pointer，空字符串指向整份文档，字段名中的 `/` 和 `~` 分别写作 `~1` 和 `~0`。 |

`schema` 检查把导出值当作业务数据，按维护者提供的内嵌模式校验。例如，读取服务指标报告的 `/latency/p95_ms`，要求第 95 百分位延迟不超过 100 毫秒。

```json
{"id":"latency-budget","kind":"schema","path":"/latency/p95_ms","schema":{"type":"number","minimum":0,"maximum":100}}
```

`accepts` 检查从导出文档的 `path` 读取模式，用它校验清单内嵌的 `instance`。在本例中，移动客户端一直发送 `{"room_id":"aurora-214","seats":4}`，因此只改变产物就能观察到客户端兼容性变化。需要覆盖其他客户端请求时，为每个样本增加一项检查。

## 内嵌模式的关键字和上限

两种检查使用同一个 JSON Schema 子集。模式可以是布尔值，或包含下表关键字的对象。各类型的约束只对相应类型的值生效。指标同时声明 `"type": "number"` 和 `maximum`，可检查值的类型和上限。出现其他模式关键字时，检查会指出其位置并拒绝，包括指向外部或本地资源的 `$ref`。

| 适用值 | 支持的关键字 |
| --- | --- |
| 任意 JSON 值 | `type` 接受单个类型名，包括 `object`、`array`、`string`、`number`、`integer`、`boolean`、`null`。`const` 按 JSON 值比较，`enum` 接受 1 至 32 个互异的值。`title` 和 `description` 可提供字符串说明。 |
| 对象 | `properties` 将字段名映射到子模式。`required` 最多列出 256 个互异的字段名。`additionalProperties` 接受布尔值，默认允许其他字段。 |
| 数组与字符串 | `items` 是应用于每一项的单个模式。`minItems`、`maxItems` 约束数组项数。`minLength`、`maxLength` 按 Unicode 标量值计数。长度边界均为非负整数。 |
| 数值 | `minimum`、`maximum` 包含边界。整数按有符号或无符号 64 位整数范围精确比较。小数和科学计数法使用 binary64，绝对值上限为 `9007199254740991`。 |

清单最多 64 KiB，导出文件最多 1 MiB。解析器拒绝重复对象键，限制每份 JSON 最多包含 32,768 个值，根节点以下最多嵌套 48 层。对象键最长 256 字节，检查路径最长 512 字节。每个模式最多包含 256 个模式节点，子模式最多嵌套 24 层，每项检查最多对 16,384 个实例节点应用模式。超过上限时，报告保留相应接收方的失败原因。
