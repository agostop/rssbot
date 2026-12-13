# Google Cloud Run + Cloud Scheduler 部署 `iovxw/rssbot` 完整指南

本指南总结了如何将 `iovxw/rssbot` 部署到 **Google Cloud Run** 的按需唤醒（Scale-to-Zero）无服务器架构中，结合 **Secret Manager** 托管敏感密钥、**Cloud Storage** 持久化订阅数据，以及 **Cloud Scheduler** 实现定时自动化触发。

---

## 1. 整体架构与核心机制

* **计算层（Cloud Run）：** 部署在 `us-central1`（符合免费额度区域要求），配置 `--min-instances 0` 实现空闲时自动缩容到零，仅在收到 HTTP 请求时启动容器。
* **端口与参数包装层：** 原版 `rssbot` 依赖命令行位置参数 `<token>` 且不是 Web 服务；通过容器入口脚本读取环境变量拼接参数，并由轻量 HTTP 包装层监听 `0.0.0.0:$PORT`（默认 `8080`）以响应 Cloud Run 健康检查与定时触发。
* **密钥管理（Secret Manager）：** 将 Telegram Bot Token 存入 Secret Manager，运行时以环境变量形式注入容器，避免明文暴露。
* **状态持久化（Cloud Storage 卷挂载）：** 使用 Cloud Run 原生 GCS 卷挂载，将存储桶挂载至容器 `/mnt/rssbot-data` 目录，持久化保存 `rssbot.json`。
* **定时调度（Cloud Scheduler）：** 使用专用服务账号签发 OIDC Token，按固定 Cron 周期向私有 Cloud Run 服务发送鉴权 HTTP 请求。

---

## 2. 关键部署步骤与命令

> **前置变量说明：** 执行以下命令前，建议在终端中先设定好常用变量，减少重复替换：
> ```bash
> export PROJECT_ID="quickstart-1563761176933"
> export REGION="us-central1"
> export SERVICE_NAME="rssbot"
> export BUCKET_NAME="rssbott"
> export SECRET_NAME="tg-bot-token"
> export IMAGE_URI="us-central1-docker.pkg.dev/${PROJECT_ID}/rssbot-repo/rssbot:latest"
> ```

### 第一步：启用所需的 Google Cloud API

确保项目已启用 Cloud Run、Artifact Registry、Secret Manager 与 Cloud Scheduler 相关 API（如使用默认计算配置，按提示启用 `compute.googleapis.com`）：

```bash
gcloud services enable \
  run.googleapis.com \
  artifactregistry.googleapis.com \
  secretmanager.googleapis.com \
  cloudscheduler.googleapis.com \
  compute.googleapis.com
```

---

### 第二步：配置 Secret Manager 托管 Bot Token

1. **创建 Secret 并写入 Telegram Bot Token：**
   ```bash
   printf "%s" "你的TELEGRAM_BOT_TOKEN" | gcloud secrets create ${SECRET_NAME} --data-file=-
   ```

2. **授予 Cloud Run 运行时服务账号读取权限（`roles/secretmanager.secretAccessor`）：**
   ```bash
   PROJECT_NUMBER=$(gcloud projects describe "${PROJECT_ID}" --format="value(projectNumber)")
   RUNTIME_SA="${PROJECT_NUMBER}-compute@developer.gserviceaccount.com"

   gcloud secrets add-iam-policy-binding ${SECRET_NAME} \
     --member="serviceAccount:${RUNTIME_SA}" \
     --role="roles/secretmanager.secretAccessor"
   ```

---

### 第三步：创建 Cloud Storage 存储桶并授权挂载

1. **在同区域（`us-central1`）创建存储桶：**
   ```bash
   gcloud storage buckets create gs://${BUCKET_NAME} \
     --location=${REGION} \
     --uniform-bucket-level-access
   ```

2. **授予运行时服务账号存储桶读写权限（`roles/storage.objectUser`）：**
   ```bash
   gcloud storage buckets add-iam-policy-binding gs://${BUCKET_NAME} \
     --member="serviceAccount:${RUNTIME_SA}" \
     --role="roles/storage.objectUser"
   ```

---

### 第四步：容器入口与镜像构建推送

1. **环境变量启动脚本示例（`entrypoint.sh`）：**
   将环境变量转换为 `rssbot` 所需的命令行位置参数与选项：
   ```sh
   #!/bin/sh
   set -eu

   : "${BOT_TOKEN:?BOT_TOKEN is required}"
   : "${API_URI:=https://api.telegram.org}"
   : "${DATABASE_PATH:=/mnt/rssbot-data/rssbot.json}"

   exec rssbot "$BOT_TOKEN" \
     --api-uri "$API_URI" \
     --database "$DATABASE_PATH" \
     ${MAX_FEED_SIZE:+--max-feed-size "$MAX_FEED_SIZE"} \
     ${MAX_INTERVAL:+--max-interval "$MAX_INTERVAL"} \
     ${MIN_INTERVAL:+--min-interval "$MIN_INTERVAL"}
   ```
   *(注：需配合监听 `0.0.0.0:8080` 的 HTTP 包装逻辑一起运行，以满足 Cloud Run 启动探针与请求触发要求。)*

2. **构建并推送镜像至 Artifact Registry：**
   ```bash
   docker build -t ${IMAGE_URI} .
   docker push ${IMAGE_URI}
   ```

---

### 第五步：部署 Cloud Run 服务

将存储桶挂载到 `/mnt/rssbot-data`，注入环境变量与 Secret，并设置为仅允许鉴权调用（`--no-allow-unauthenticated`）：

```bash
gcloud run deploy ${SERVICE_NAME} \
  --image ${IMAGE_URI} \
  --region ${REGION} \
  --min-instances 0 \
  --max-instances 2 \
  --memory 512Mi \
  --cpu 1 \
  --no-allow-unauthenticated \
  --add-volume name=rssbot-store,type=cloud-storage,bucket=${BUCKET_NAME} \
  --add-volume-mount volume=rssbot-store,mount-path=/mnt/rssbot-data \
  --set-env-vars "API_URI=https://api.telegram.org,DATABASE_PATH=/mnt/rssbot-data/rssbot.json" \
  --set-secrets "BOT_TOKEN=${SECRET_NAME}:latest"
```

获取已部署服务的完整 HTTPS 访问地址：

```bash
SERVICE_URL=$(gcloud run services describe ${SERVICE_NAME} --region ${REGION} --format="value(status.url)")
echo "${SERVICE_URL}"
```

---

### 第六步：配置 Cloud Scheduler 定时触发

1. **创建调度专用服务账号并授予调用权限（`roles/run.invoker`）：**
   ```bash
   SCHEDULER_SA="rssbot-scheduler@${PROJECT_ID}.iam.gserviceaccount.com"

   gcloud iam service-accounts create rssbot-scheduler \
     --display-name="RSSBot Cloud Scheduler Invoker"

   gcloud run services add-iam-policy-binding ${SERVICE_NAME} \
     --region ${REGION} \
     --member="serviceAccount:${SCHEDULER_SA}" \
     --role="roles/run.invoker"
   ```

2. **创建定时任务（示例为每 5 分钟触发一次）：**
   ```bash
   gcloud scheduler jobs create http rssbot-tick \
     --location=${REGION} \
     --schedule="*/5 * * * *" \
     --uri="${SERVICE_URL}" \
     --http-method=GET \
     --oidc-service-account-email="${SCHEDULER_SA}" \
     --oidc-token-audience="${SERVICE_URL}"
   ```

3. **手动触发验证：**
   ```bash
   gcloud scheduler jobs run rssbot-tick --location=${REGION}
   ```

---

## 3. 日常运维与排查常用命令

### 查看日志
* **查看 Cloud Run 服务运行日志：**
  ```bash
  gcloud run services logs read ${SERVICE_NAME} --region ${REGION} --limit 50
  ```
* **查看 Cloud Scheduler 调度日志：**
  ```bash
  gcloud logging read 'resource.type="cloud_scheduler_job" AND resource.labels.job_id="rssbot-tick" AND resource.labels.location="us-central1"' \
    --limit 20 \
    --format="table(timestamp,severity,jsonPayload.status,textPayload,jsonPayload.message)"
  ```

### 管理定时任务与轮换密钥
* **暂停 / 恢复定时任务：**
  ```bash
  gcloud scheduler jobs pause rssbot-tick --location=${REGION}
  gcloud scheduler jobs resume rssbot-tick --location=${REGION}
  ```
* **修改定时频率（例如改为每 15 分钟一次）：**
  ```bash
  gcloud scheduler jobs update http rssbot-tick \
    --location=${REGION} \
    --schedule="*/15 * * * *"
  ```
* **更新 Telegram Bot Token（无需重打镜像）：**
  ```bash
  printf "%s" "新的TELEGRAM_BOT_TOKEN" | gcloud secrets versions add ${SECRET_NAME} --data-file=-
  ```

---

## 4. 成本与稳定性注意事项

1. **控制定时频率与存储写入：** Cloud Storage 每月包含 5,000 次 Class A 写入操作和 50,000 次 Class B 读取操作免费额度，建议定时任务间隔设为 5～15 分钟以上，避免高频空跑写入产生额外费用。
2. **避免并发写冲突：** 由于状态保存在单个 `rssbot.json` 文件中，定时调度场景建议保持单任务顺序触发（可将 `--max-instances` 设为 `1` 或保持低并发），防止多个实例同时覆盖同一状态文件。
3. **免费任务数量限制：** 每个结算账号每月前 3 个 Cloud Scheduler 任务免费，注意核对同账号下其他项目的任务总数。


创建container:
gcloud run deploy wallos   --image us-central1-docker.pkg.dev/quickstart-1563761176933/wallos-repo/wallos:latest \
--port=80  --region us-central1   --min-instances 0   --max-instances 1   --memory 1Gi   --cpu 2 \
--no-allow-unauthenticated \
--set-env-vars "WALLOS_DB_STORAGE_PATH=/mnt/data/wallos.db,WALLOS_NOTIFICATION_TRIGGER_TOKEN=b35b03614fe1c14907962815c954c9ae416928c0323587c92daa02b519fb9b56" \
--add-volume name=data-vol,type=cloud-storage,bucket=rssbott,mount-options="only-dir=wallos" \
--add-volume-mount volume=data-vol,mount-path=/mnt/data

创建scheduler:
gcloud scheduler jobs create http wallos-notify-job \
  --location=us-central1 \
  --schedule="0 8 * * *" \
  --time-zone="Asia/Shanghai" \
  --uri="https://wallos-6q7x6jitba-uc.a.run.app/api/notifications/trigger.php" \
  --http-method=POST \
  --headers="X-Wallos-Trigger-Token=b35b03614fe1c14907962815c954c9ae416928c0323587c92daa02b519fb9b56" \
  --oidc-service-account-email="155909926002-compute@developer.gserviceaccount.com" \
  --oidc-token-audience="https://wallos-6q7x6jitba-uc.a.run.app"

访问：gcloud run services proxy wallos --region us-central1