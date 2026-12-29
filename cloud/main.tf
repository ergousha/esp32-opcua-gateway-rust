# Product cloud resources for the ESP32 OPC UA Gateway (`Product = "gateway"`),
# outside the platform's Terraform state (PLATFORM.md §10):
#
#   - DynamoDB `gateway-configs` (PAY_PER_REQUEST, capped 10 RRU / 25 WRU)
#   - Go Lambda `gateway-api` (provided.al2023, AWS_IAM Function URL)
#   - Telemetry ingest pipeline:
#       IoT Rule `gateway_opcua_telemetry_ingest` (Basic Ingest & dt/+/opcua, killable)
#       -> Amazon Data Firehose `gateway-telemetry` (300 s prod / 60 s HIL buffer, GZIP)
#       -> Go Transform Lambda `gateway-ingest` (gunzip + dt_ms + alias -> UUIDv7)
#       -> Private S3 `gateway-telemetry-<account>` (Hive-partitioned .ndjson.gz, CORS for browser presigned GET)
#   - Static Web SPA hosting:
#       Private S3 `gateway-web-<account>` + CloudFront + OAC + CSP function
#       + CloudFront Free flat-rate plan subscription (account slot 3 of 3)
#       + SSM `/iot-platform/products/gateway/web`

data "aws_caller_identity" "current" {}
data "aws_region" "current" {}

data "aws_ssm_parameter" "platform" {
  name = "/iot-platform/products/gateway/platform"
}

data "aws_ssm_parameter" "portal_auth" {
  name = "/iot-platform/portal/auth"
}

data "aws_cloudfront_cache_policy" "caching_optimized" {
  name = "Managed-CachingOptimized"
}

locals {
  account_id  = data.aws_caller_identity.current.account_id
  region      = data.aws_region.current.region
  platform    = jsondecode(data.aws_ssm_parameter.platform.value)
  portal_auth = jsondecode(data.aws_ssm_parameter.portal_auth.value)
  iot_arn     = "arn:aws:iot:${local.region}:${local.account_id}"
  web_origin  = "https://${aws_cloudfront_distribution.web.domain_name}"

  web_connect_src = [
    "'self'",
    local.portal_auth.auth_origin,
    "https://cognito-identity.${local.region}.amazonaws.com",
    "https://*.lambda-url.${local.region}.on.aws",
    "https://${aws_s3_bucket.telemetry.bucket_regional_domain_name}",
  ]

  web_csp = join("; ", [
    "default-src 'none'",
    "script-src 'self'",
    "style-src 'self'",
    "img-src 'self' data:",
    "connect-src ${join(" ", local.web_connect_src)}",
    "frame-ancestors 'none'",
    "frame-src 'none'",
    "base-uri 'none'",
    "form-action 'none'",
    "object-src 'none'",
  ])

  web_headers = {
    "content-security-policy"    = local.web_csp
    "x-frame-options"            = "DENY"
    "strict-transport-security"  = "max-age=63072000; includeSubDomains"
    "x-content-type-options"     = "nosniff"
    "referrer-policy"            = "no-referrer"
    "permissions-policy"         = "camera=(), microphone=(), geolocation=(), usb=(), serial=(), bluetooth=(), hid=(), payment=(), clipboard-read=()"
    "cross-origin-opener-policy" = "same-origin"
  }
}

# ---------------------------------------------------------------------------
# DynamoDB: gateway-configs (CURRENT + ALIASES + VERSION#<06d>, gzipped tags)
# ---------------------------------------------------------------------------
resource "aws_dynamodb_table" "configs" {
  name         = "gateway-configs"
  billing_mode = "PAY_PER_REQUEST"
  hash_key     = "pk"
  range_key    = "slot"

  attribute {
    name = "pk"
    type = "S"
  }

  attribute {
    name = "slot"
    type = "S"
  }

  on_demand_throughput {
    max_read_request_units  = 10
    max_write_request_units = 25
  }
}

# ---------------------------------------------------------------------------
# Private S3 bucket: telemetry archives (gzipped NDJSON, presigned GET CORS)
# ---------------------------------------------------------------------------
resource "aws_s3_bucket" "telemetry" {
  bucket = "gateway-telemetry-${local.account_id}"
}

resource "aws_s3_bucket_public_access_block" "telemetry" {
  bucket                  = aws_s3_bucket.telemetry.id
  block_public_acls       = true
  block_public_policy     = true
  ignore_public_acls      = true
  restrict_public_buckets = true
}

resource "aws_s3_bucket_ownership_controls" "telemetry" {
  bucket = aws_s3_bucket.telemetry.id
  rule {
    object_ownership = "BucketOwnerEnforced"
  }
}

resource "aws_s3_bucket_server_side_encryption_configuration" "telemetry" {
  bucket = aws_s3_bucket.telemetry.id
  rule {
    apply_server_side_encryption_by_default {
      sse_algorithm = "AES256"
    }
  }
}

resource "aws_s3_bucket_lifecycle_configuration" "telemetry" {
  bucket = aws_s3_bucket.telemetry.id

  rule {
    id     = "abort-incomplete-multipart-uploads"
    status = "Enabled"
    filter {}
    abort_incomplete_multipart_upload {
      days_after_initiation = 1
    }
  }

  rule {
    id     = "expire-telemetry"
    status = "Enabled"
    filter {
      prefix = "telemetry/"
    }
    expiration {
      days = var.telemetry_retention_days
    }
  }

  rule {
    id     = "expire-errors"
    status = "Enabled"
    filter {
      prefix = "errors/"
    }
    expiration {
      days = 14
    }
  }
}

data "aws_iam_policy_document" "telemetry_bucket" {
  statement {
    sid     = "TLSOnly"
    effect  = "Deny"
    actions = ["s3:*"]
    resources = [
      aws_s3_bucket.telemetry.arn,
      "${aws_s3_bucket.telemetry.arn}/*",
    ]
    principals {
      type        = "*"
      identifiers = ["*"]
    }
    condition {
      test     = "Bool"
      variable = "aws:SecureTransport"
      values   = ["false"]
    }
  }
}

resource "aws_s3_bucket_policy" "telemetry" {
  bucket     = aws_s3_bucket.telemetry.id
  policy     = data.aws_iam_policy_document.telemetry_bucket.json
  depends_on = [aws_s3_bucket_public_access_block.telemetry]
}

# Strict read-only CORS pinned to the web CloudFront origin for browser-side
# DecompressionStream('gzip') fetches of presigned .ndjson.gz archive URLs.
resource "aws_s3_bucket_cors_configuration" "telemetry" {
  bucket = aws_s3_bucket.telemetry.id

  cors_rule {
    allowed_methods = ["GET", "HEAD"]
    allowed_origins = [local.web_origin]
    allowed_headers = []
    expose_headers  = ["Content-Length", "Content-Type", "ETag", "Last-Modified"]
    max_age_seconds = 3600
  }
}

# ---------------------------------------------------------------------------
# CloudWatch Log Groups (1-3 days required by cloud.rego)
# ---------------------------------------------------------------------------
resource "aws_cloudwatch_log_group" "api" {
  name              = "/aws/lambda/gateway-api"
  retention_in_days = 3
}

resource "aws_cloudwatch_log_group" "ingest" {
  name              = "/aws/lambda/gateway-ingest"
  retention_in_days = 3
}

# ---------------------------------------------------------------------------
# Go Lambda builds (provided.al2023, static Linux/amd64 binaries)
# ---------------------------------------------------------------------------
resource "terraform_data" "build_api" {
  triggers_replace = {
    source_hash = sha256(join("", concat(
      [
        filesha256("${path.module}/go.mod"),
        filesha256("${path.module}/go.sum"),
      ],
      [for f in sort(fileset("${path.module}/lambda/gateway_api", "*.go")) : filesha256("${path.module}/lambda/gateway_api/${f}")],
      [for f in sort(fileset("${path.module}/internal", "**/*.go")) : filesha256("${path.module}/internal/${f}")],
    )))
  }

  provisioner "local-exec" {
    working_dir = path.module
    command     = "GOOS=linux GOARCH=amd64 CGO_ENABLED=0 go build -trimpath -ldflags='-s -w' -o lambda/gateway_api/bootstrap ./lambda/gateway_api"
  }
}

data "archive_file" "api_zip" {
  type        = "zip"
  source_file = "${path.module}/lambda/gateway_api/bootstrap"
  output_path = "${path.module}/.build/gateway_api.zip"
  depends_on  = [terraform_data.build_api]
}

resource "terraform_data" "build_ingest" {
  triggers_replace = {
    source_hash = sha256(join("", concat(
      [
        filesha256("${path.module}/go.mod"),
        filesha256("${path.module}/go.sum"),
      ],
      [for f in sort(fileset("${path.module}/lambda/gateway_ingest", "*.go")) : filesha256("${path.module}/lambda/gateway_ingest/${f}")],
      [for f in sort(fileset("${path.module}/internal", "**/*.go")) : filesha256("${path.module}/internal/${f}")],
    )))
  }

  provisioner "local-exec" {
    working_dir = path.module
    command     = "GOOS=linux GOARCH=amd64 CGO_ENABLED=0 go build -trimpath -ldflags='-s -w' -o lambda/gateway_ingest/bootstrap ./lambda/gateway_ingest"
  }
}

data "archive_file" "ingest_zip" {
  type        = "zip"
  source_file = "${path.module}/lambda/gateway_ingest/bootstrap"
  output_path = "${path.module}/.build/gateway_ingest.zip"
  depends_on  = [terraform_data.build_ingest]
}

# ---------------------------------------------------------------------------
# gateway-api Lambda + AWS_IAM Function URL (least-privilege IAM)
# ---------------------------------------------------------------------------
data "aws_iam_policy_document" "lambda_assume" {
  statement {
    actions = ["sts:AssumeRole"]
    principals {
      type        = "Service"
      identifiers = ["lambda.amazonaws.com"]
    }
  }
}

resource "aws_iam_role" "api" {
  name               = "gateway-api-role"
  assume_role_policy = data.aws_iam_policy_document.lambda_assume.json
}

resource "aws_iam_role_policy" "api" {
  name = "gateway-api-policy"
  role = aws_iam_role.api.id

  policy = jsonencode({
    Version = "2012-10-17"
    Statement = [
      {
        Sid      = "Logs"
        Effect   = "Allow"
        Action   = ["logs:CreateLogStream", "logs:PutLogEvents"]
        Resource = "${aws_cloudwatch_log_group.api.arn}:*"
      },
      {
        Sid    = "ConfigsTable"
        Effect = "Allow"
        Action = [
          "dynamodb:GetItem",
          "dynamodb:PutItem",
          "dynamodb:DeleteItem",
          "dynamodb:Query",
        ]
        Resource = aws_dynamodb_table.configs.arn
      },
      {
        Sid      = "OpcuaShadow"
        Effect   = "Allow"
        Action   = ["iot:GetThingShadow", "iot:UpdateThingShadow"]
        Resource = "${local.iot_arn}:thing/*/opcua"
      },
      {
        # Read-only check of platform shadow telemetry.enabled (PLATFORM.md §6:
        # product cloud code must never write shadow/name/platform).
        Sid      = "PlatformShadowReadOnly"
        Effect   = "Allow"
        Action   = ["iot:GetThingShadow"]
        Resource = "${local.iot_arn}:thing/*/platform"
      },
      {
        Sid      = "RetainedBundles"
        Effect   = "Allow"
        Action   = ["iot:Publish", "iot:RetainPublish"]
        Resource = "${local.iot_arn}:topic/cmd/*/opcua/tags/*"
      },
      {
        Sid    = "ProductGroups"
        Effect = "Allow"
        Action = ["iot:ListThingsInThingGroup"]
        Resource = [
          "${local.iot_arn}:thinggroup/${local.platform.fleet_group}",
          "${local.iot_arn}:thinggroup/${local.platform.canary_group}",
          "${local.iot_arn}:thinggroup/${local.platform.excluded_group}",
        ]
      },
      {
        Sid      = "TelemetryList"
        Effect   = "Allow"
        Action   = ["s3:ListBucket"]
        Resource = aws_s3_bucket.telemetry.arn
        Condition = {
          StringLike = {
            "s3:prefix" = ["telemetry/*"]
          }
        }
      },
      {
        Sid      = "TelemetryRead"
        Effect   = "Allow"
        Action   = ["s3:GetObject"]
        Resource = "${aws_s3_bucket.telemetry.arn}/telemetry/*"
      },
    ]
  })
}

resource "aws_lambda_function" "api" {
  function_name    = "gateway-api"
  role             = aws_iam_role.api.arn
  runtime          = "provided.al2023"
  handler          = "bootstrap"
  filename         = data.archive_file.api_zip.output_path
  source_code_hash = data.archive_file.api_zip.output_base64sha256

  memory_size = 128
  timeout     = 30

  environment {
    variables = {
      CONFIG_TABLE      = aws_dynamodb_table.configs.name
      IOT_ENDPOINT      = local.platform.iot_endpoint
      FLEET_GROUP       = local.platform.fleet_group
      EXCLUDED_GROUP    = local.platform.excluded_group
      TELEMETRY_BUCKET  = aws_s3_bucket.telemetry.bucket
      ALLOWED_ORIGIN    = local.web_origin
      OWNER_ROLES       = jsonencode([local.portal_auth.owner_role_name])
      VIEWER_ROLES      = jsonencode([local.portal_auth.viewer_role_name])
      DEFAULT_TENANT_ID = "default"
    }
  }

  depends_on = [
    aws_cloudwatch_log_group.api,
    aws_iam_role_policy.api,
  ]
}

resource "aws_lambda_function_url" "api" {
  function_name      = aws_lambda_function.api.function_name
  authorization_type = "AWS_IAM"

  cors {
    allow_origins  = [local.web_origin]
    allow_methods  = ["GET", "PUT", "POST"]
    allow_headers  = ["authorization", "content-type", "if-match", "x-amz-date", "x-amz-security-token", "x-amz-content-sha256"]
    expose_headers = ["etag"]
    max_age        = 3600
  }
}

# ---------------------------------------------------------------------------
# Telemetry Ingest: IoT Rule -> Firehose -> gateway-ingest Lambda -> S3
# ---------------------------------------------------------------------------
resource "aws_iam_role" "ingest" {
  name               = "gateway-ingest-role"
  assume_role_policy = data.aws_iam_policy_document.lambda_assume.json
}

resource "aws_iam_role_policy" "ingest" {
  name = "gateway-ingest-policy"
  role = aws_iam_role.ingest.id

  policy = jsonencode({
    Version = "2012-10-17"
    Statement = [
      {
        Sid      = "Logs"
        Effect   = "Allow"
        Action   = ["logs:CreateLogStream", "logs:PutLogEvents"]
        Resource = "${aws_cloudwatch_log_group.ingest.arn}:*"
      },
      {
        Sid      = "ReadAliases"
        Effect   = "Allow"
        Action   = ["dynamodb:GetItem"]
        Resource = aws_dynamodb_table.configs.arn
      },
      {
        Sid      = "ReingestOverflow"
        Effect   = "Allow"
        Action   = ["firehose:PutRecordBatch"]
        Resource = "arn:aws:firehose:${local.region}:${local.account_id}:deliverystream/gateway-telemetry"
      },
    ]
  })
}

resource "aws_lambda_function" "ingest" {
  function_name    = "gateway-ingest"
  role             = aws_iam_role.ingest.arn
  runtime          = "provided.al2023"
  handler          = "bootstrap"
  filename         = data.archive_file.ingest_zip.output_path
  source_code_hash = data.archive_file.ingest_zip.output_base64sha256

  memory_size = 128
  # Firehose transform Lambdas require timeout >= 60 s.
  timeout = 60

  environment {
    variables = {
      CONFIG_TABLE      = aws_dynamodb_table.configs.name
      DEFAULT_TENANT_ID = "default"
      DELIVERY_STREAM   = "gateway-telemetry"
    }
  }

  depends_on = [
    aws_cloudwatch_log_group.ingest,
    aws_iam_role_policy.ingest,
  ]
}

data "aws_iam_policy_document" "firehose_assume" {
  statement {
    actions = ["sts:AssumeRole"]
    principals {
      type        = "Service"
      identifiers = ["firehose.amazonaws.com"]
    }
    condition {
      test     = "StringEquals"
      variable = "aws:SourceAccount"
      values   = [local.account_id]
    }
  }
}

resource "aws_iam_role" "firehose" {
  name               = "gateway-firehose-role"
  assume_role_policy = data.aws_iam_policy_document.firehose_assume.json
}

resource "aws_iam_role_policy" "firehose" {
  name = "gateway-firehose-policy"
  role = aws_iam_role.firehose.id

  policy = jsonencode({
    Version = "2012-10-17"
    Statement = [
      {
        Sid    = "TelemetryS3Write"
        Effect = "Allow"
        Action = [
          "s3:AbortMultipartUpload",
          "s3:GetBucketLocation",
          "s3:GetObject",
          "s3:ListBucket",
          "s3:ListBucketMultipartUploads",
          "s3:PutObject",
        ]
        Resource = [
          aws_s3_bucket.telemetry.arn,
          "${aws_s3_bucket.telemetry.arn}/*",
        ]
      },
      {
        Sid      = "InvokeIngestTransform"
        Effect   = "Allow"
        Action   = ["lambda:InvokeFunction", "lambda:GetFunctionConfiguration"]
        Resource = [aws_lambda_function.ingest.arn, "${aws_lambda_function.ingest.arn}:*"]
      },
    ]
  })
}

resource "aws_kinesis_firehose_delivery_stream" "telemetry" {
  name        = "gateway-telemetry"
  destination = "extended_s3"

  extended_s3_configuration {
    role_arn            = aws_iam_role.firehose.arn
    bucket_arn          = aws_s3_bucket.telemetry.arn
    buffering_size      = 5
    buffering_interval  = var.firehose_buffer_interval_s
    compression_format  = "GZIP"
    prefix              = "telemetry/dt=!{timestamp:yyyy-MM-dd}/hr=!{timestamp:HH}/"
    error_output_prefix = "errors/!{firehose:error-output-type}/dt=!{timestamp:yyyy-MM-dd}/"

    processing_configuration {
      enabled = true

      processors {
        type = "Lambda"

        parameters {
          parameter_name  = "LambdaArn"
          parameter_value = "${aws_lambda_function.ingest.arn}:$LATEST"
        }
        parameters {
          parameter_name  = "BufferSizeInMBs"
          parameter_value = "1"
        }
        parameters {
          parameter_name  = "BufferIntervalInSeconds"
          parameter_value = "60"
        }
      }
    }
  }

  depends_on = [aws_iam_role_policy.firehose]
}

data "aws_iam_policy_document" "telemetry_rule_assume" {
  statement {
    actions = ["sts:AssumeRole"]
    principals {
      type        = "Service"
      identifiers = ["iot.amazonaws.com"]
    }
    condition {
      test     = "StringEquals"
      variable = "aws:SourceAccount"
      values   = [local.account_id]
    }
    condition {
      test     = "ArnEquals"
      variable = "aws:SourceArn"
      values   = ["${local.iot_arn}:rule/gateway_opcua_telemetry_ingest"]
    }
  }
}

resource "aws_iam_role" "telemetry_rule" {
  name               = "gateway-telemetry-rule-role"
  assume_role_policy = data.aws_iam_policy_document.telemetry_rule_assume.json
}

resource "aws_iam_role_policy" "telemetry_rule" {
  name = "gateway-telemetry-rule-policy"
  role = aws_iam_role.telemetry_rule.id

  policy = jsonencode({
    Version = "2012-10-17"
    Statement = [{
      Sid      = "PutToFirehose"
      Effect   = "Allow"
      Action   = ["firehose:PutRecord"]
      Resource = aws_kinesis_firehose_delivery_stream.telemetry.arn
    }]
  })
}

# Works identically for Basic Ingest ($aws/rules/gateway_opcua_telemetry_ingest/<thing>)
# and standard MQTT publishes on dt/<thing>/opcua. Enabled by default ($0.00 idle
# while devices have platform shadow desired.telemetry.enabled = false); the
# platform's guard traffic scope disables every enabled gateway_* rule on trip.
resource "aws_iot_topic_rule" "opcua_telemetry_ingest" {
  name        = "gateway_opcua_telemetry_ingest"
  description = "OPC UA gzip telemetry batches -> Firehose -> gateway-ingest Lambda -> S3."
  enabled     = true
  sql         = "SELECT encode(*, 'base64') AS gz, clientid() AS thing, timestamp() AS ts FROM 'dt/+/opcua'"
  sql_version = "2016-03-23"
  tags        = { killable = "true" }

  firehose {
    delivery_stream_name = aws_kinesis_firehose_delivery_stream.telemetry.name
    role_arn             = aws_iam_role.telemetry_rule.arn
    separator            = "\n"
  }

  depends_on = [aws_iam_role_policy.telemetry_rule]
}

# ---------------------------------------------------------------------------
# Web SPA hosting: private S3 + CloudFront + OAC + CSP + Free plan (slot 3/3)
# ---------------------------------------------------------------------------
resource "aws_s3_bucket" "web" {
  bucket = "gateway-web-${local.account_id}"
}

resource "aws_s3_bucket_public_access_block" "web" {
  bucket                  = aws_s3_bucket.web.id
  block_public_acls       = true
  block_public_policy     = true
  ignore_public_acls      = true
  restrict_public_buckets = true
}

resource "aws_s3_bucket_ownership_controls" "web" {
  bucket = aws_s3_bucket.web.id
  rule {
    object_ownership = "BucketOwnerEnforced"
  }
}

resource "aws_s3_bucket_server_side_encryption_configuration" "web" {
  bucket = aws_s3_bucket.web.id
  rule {
    apply_server_side_encryption_by_default {
      sse_algorithm = "AES256"
    }
  }
}

resource "aws_s3_bucket_lifecycle_configuration" "web" {
  bucket = aws_s3_bucket.web.id

  rule {
    id     = "abort-incomplete-multipart-uploads"
    status = "Enabled"
    filter {}
    abort_incomplete_multipart_upload {
      days_after_initiation = 1
    }
  }
}

resource "aws_cloudfront_origin_access_control" "web" {
  name                              = "gateway-web"
  description                       = "Gateway config manager SPA in ${aws_s3_bucket.web.id}"
  origin_access_control_origin_type = "s3"
  signing_behavior                  = "always"
  signing_protocol                  = "sigv4"
}

resource "aws_cloudfront_function" "web_headers" {
  name    = "gateway-web-headers"
  comment = "Gateway web SPA security headers and CSP"
  runtime = "cloudfront-js-2.0"
  publish = true
  code    = <<-EOT
    var HEADERS = ${jsonencode(local.web_headers)};

    function handler(event) {
      var headers = event.response.headers;
      for (var name in HEADERS) {
        headers[name] = { value: HEADERS[name] };
      }
      return event.response;
    }
  EOT
}

# Dedicated WAFv2 Web ACL (us-east-1, CLOUDFRONT scope) bundled into the
# CloudFront Free flat-rate plan ($0/month, up to 5 rules covered).
resource "aws_wafv2_web_acl" "web" {
  name        = "gateway-web"
  region      = "us-east-1"
  scope       = "CLOUDFRONT"
  description = "WAFv2 Web ACL covered by the gateway-web CloudFront Free flat-rate plan."

  default_action {
    allow {}
  }

  rule {
    name     = "AWS-AWSManagedRulesAmazonIpReputationList"
    priority = 0

    override_action {
      count {}
    }

    statement {
      managed_rule_group_statement {
        name        = "AWSManagedRulesAmazonIpReputationList"
        vendor_name = "AWS"
      }
    }

    visibility_config {
      cloudwatch_metrics_enabled = true
      metric_name                = "gateway-web-ip-reputation"
      sampled_requests_enabled   = true
    }
  }

  rule {
    name     = "AWS-AWSManagedRulesCommonRuleSet"
    priority = 1

    override_action {
      count {}
    }

    statement {
      managed_rule_group_statement {
        name        = "AWSManagedRulesCommonRuleSet"
        vendor_name = "AWS"
      }
    }

    visibility_config {
      cloudwatch_metrics_enabled = true
      metric_name                = "gateway-web-common-rules"
      sampled_requests_enabled   = true
    }
  }

  rule {
    name     = "AWS-AWSManagedRulesKnownBadInputsRuleSet"
    priority = 2

    override_action {
      count {}
    }

    statement {
      managed_rule_group_statement {
        name        = "AWSManagedRulesKnownBadInputsRuleSet"
        vendor_name = "AWS"
      }
    }

    visibility_config {
      cloudwatch_metrics_enabled = true
      metric_name                = "gateway-web-known-bad-inputs"
      sampled_requests_enabled   = true
    }
  }

  visibility_config {
    cloudwatch_metrics_enabled = true
    metric_name                = "gateway-web"
    sampled_requests_enabled   = true
  }
}

resource "aws_cloudfront_distribution" "web" {
  enabled             = true
  comment             = "gateway config manager web SPA"
  is_ipv6_enabled     = true
  http_version        = "http2"
  price_class         = "PriceClass_All"
  default_root_object = "index.html"
  web_acl_id          = aws_wafv2_web_acl.web.arn

  origin {
    origin_id                = "gateway-web"
    domain_name              = aws_s3_bucket.web.bucket_regional_domain_name
    origin_access_control_id = aws_cloudfront_origin_access_control.web.id
  }

  default_cache_behavior {
    target_origin_id       = "gateway-web"
    allowed_methods        = ["GET", "HEAD"]
    cached_methods         = ["GET", "HEAD"]
    viewer_protocol_policy = "redirect-to-https"
    cache_policy_id        = data.aws_cloudfront_cache_policy.caching_optimized.id
    compress               = true

    function_association {
      event_type   = "viewer-response"
      function_arn = aws_cloudfront_function.web_headers.arn
    }
  }

  dynamic "custom_error_response" {
    for_each = toset([403, 404])
    content {
      error_code            = custom_error_response.value
      error_caching_min_ttl = 300
    }
  }

  restrictions {
    geo_restriction {
      restriction_type = "none"
    }
  }

  viewer_certificate {
    cloudfront_default_certificate = true
  }
}

data "aws_iam_policy_document" "web_bucket" {
  statement {
    sid       = "CloudFrontReadsWeb"
    actions   = ["s3:GetObject"]
    resources = ["${aws_s3_bucket.web.arn}/*"]
    principals {
      type        = "Service"
      identifiers = ["cloudfront.amazonaws.com"]
    }
    condition {
      test     = "StringEquals"
      variable = "AWS:SourceArn"
      values   = [aws_cloudfront_distribution.web.arn]
    }
  }

  statement {
    sid     = "TLSOnly"
    effect  = "Deny"
    actions = ["s3:*"]
    resources = [
      aws_s3_bucket.web.arn,
      "${aws_s3_bucket.web.arn}/*",
    ]
    principals {
      type        = "*"
      identifiers = ["*"]
    }
    condition {
      test     = "Bool"
      variable = "aws:SecureTransport"
      values   = ["false"]
    }
  }
}

resource "aws_s3_bucket_policy" "web" {
  bucket     = aws_s3_bucket.web.id
  policy     = data.aws_iam_policy_document.web_bucket.json
  depends_on = [aws_s3_bucket_public_access_block.web]
}

# Account slot 3 of 3 for CloudFront Free flat-rate plans ($0/month, no overage).
# Register aws_cloudfront_distribution.web.arn in iot-platform-infra's
# product_cloudfront_distributions so ota_controller monitors it hourly.
resource "aws_pricingplanmanager_subscription" "web" {
  plan_family   = "CloudFront"
  plan_tier     = "FREE"
  resource_arns = [aws_cloudfront_distribution.web.arn, aws_wafv2_web_acl.web.arn]

  lifecycle {
    prevent_destroy = true
  }
}

resource "aws_ssm_parameter" "web" {
  name        = "/iot-platform/products/gateway/web"
  type        = "String"
  description = "Public origin and CloudFront distribution ARN of the gateway web SPA (JSON) for iot-platform-infra."
  value = jsonencode({
    origin           = local.web_origin
    distribution_arn = aws_cloudfront_distribution.web.arn
  })
}

resource "aws_s3_object" "web_config" {
  bucket        = aws_s3_bucket.web.id
  key           = "config.json"
  content_type  = "application/json"
  cache_control = "max-age=60"
  content = jsonencode({
    mode             = "aws"
    region           = local.region
    userPoolId       = local.portal_auth.user_pool_id
    userPoolEndpoint = local.portal_auth.user_pool_endpoint
    clientId         = try(local.portal_auth.gateway_web_client_id, "")
    authOrigin       = local.portal_auth.auth_origin
    identityPoolId   = local.portal_auth.identity_pool_id
    apiUrl           = trimsuffix(aws_lambda_function_url.api.function_url, "/")
  })

  depends_on = [aws_s3_bucket_policy.web]
}
