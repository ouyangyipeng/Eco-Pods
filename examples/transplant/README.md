# 同一份房间配置，能归档，也能完成预订吗？

Maple 会议室原有 6 个座位。把容量改成 4 后，配置仍满足两个接收方的结构要求。归档器照常保存四人和五人的请求，预订服务却只能完成四人预订。把容量恢复到 5，原来的五人请求就能成功。

## 运行示例

在仓库根目录运行 `cargo install --locked --path .` 安装 CLI。`ecopods demo` 会首次投放容量 4 的配置，用相同字节再试一次，最后投放修复版本。若要查看独立 MicroVM 的观测和签名交付回执，先启动专用网关并在客户端终端设置环境变量，然后运行下面的命令。[网关配置](../../runtime/README.md)

```sh
ecopods demo --live --state .ecopods/reservations
```

## 四人、五人请求的预期结果

两个接收程序都在自己的 Python 进程内处理请求，每个案例从空的 SQLite 数据库开始。归档器写入房间配置和请求，提交后重新打开数据库，读出已保存的人数。预订服务在一笔事务内扣减余位并记录预订，返回业务状态码和实际订到的座位数。[归档程序](archive.sh) · [预订程序](booking.sh)

| 房间容量 | 归档读回 | 四人预订 | 五人预订 |
| --- | --- | --- | --- |
| 参照 6 席 | 分别读回 4 人、5 人 | 201，订到 4 席 | 201，订到 5 席 |
| 候选 4 席 | 分别读回 4 人、5 人 | 201，订到 4 席 | 409，订到 0 席 |
| 修复 5 席 | 分别读回 4 人、5 人 | 201，订到 4 席 | 201，订到 5 席 |

要逐步检查交付，从仓库根目录运行以下命令。`produce.sh` 从输入生成规范化的 `settings.json`。清单为每个接收方指定程序、程序的 SHA-256、四人和五人请求，以及各自应观察到的业务结果。[工作流清单](workflow.json)

```sh
sample=examples/transplant
state=$(mktemp -d)
ecopods install "$sample/workflow.json" --state "$state"
ecopods run "$sample/produce.sh" --id four-seat-room --state "$state" \
  --input "settings.json=$sample/candidate.json"
ecopods deliver four-seat-room --to archive --op archive-four --state "$state"
```

检查预订服务时，五人请求会使下列命令返回非零退出码。JSON 中可以对照参照的 `201` 与候选的 `409`。

```sh
ecopods gate four-seat-room --to booking --state "$state" --json
```

用同一个状态目录运行修复版。预订服务会优先重跑上次失败的五人请求。归档是这份工作流的唯一入口，预订服务还要核对归档方对同一导出的真实回执。以下序号适用于上面新建的状态目录，已有状态请使用归档回执中的 `body.effect_id`。

```sh
ecopods run "$sample/produce.sh" --id five-seat-room --state "$state" \
  --input "settings.json=$sample/restored.json"
ecopods explain five-seat-room --state "$state" --json
ecopods explain five-seat-room --state "$state" --output "$state/reservations.html"
ecopods deliver five-seat-room --to archive --op archive-five --state "$state"
ecopods deliver five-seat-room --to booking --from archive/2 --op book-five --state "$state"
```
