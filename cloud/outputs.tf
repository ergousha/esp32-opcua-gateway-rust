output "web_url" {
  description = "Gateway Config Manager web SPA URL."
  value       = "${local.web_origin}/"
}

output "web_bucket_name" {
  description = "Private S3 bucket scripts/web-deploy.sh uploads the SPA to."
  value       = aws_s3_bucket.web.id
}

output "web_distribution_arn" {
  description = "CloudFront distribution ARN to register in iot-platform-infra product_cloudfront_distributions."
  value       = aws_cloudfront_distribution.web.arn
}

output "api_function_url" {
  description = "AWS_IAM Lambda Function URL for gateway-api."
  value       = aws_lambda_function_url.api.function_url
}

output "configs_table_name" {
  description = "DynamoDB table storing gateway configs, append-only aliases, and version snapshots."
  value       = aws_dynamodb_table.configs.name
}

output "telemetry_bucket_name" {
  description = "Private S3 bucket storing Hive-partitioned gzipped NDJSON telemetry objects."
  value       = aws_s3_bucket.telemetry.bucket
}

output "firehose_stream_name" {
  description = "Amazon Data Firehose delivery stream feeding gateway-telemetry."
  value       = aws_kinesis_firehose_delivery_stream.telemetry.name
}

output "iot_rule_name" {
  description = "IoT Topic Rule name (Basic Ingest: $aws/rules/gateway_opcua_telemetry_ingest/<thing>)."
  value       = aws_iot_topic_rule.opcua_telemetry_ingest.name
}
