variable "telemetry_retention_days" {
  description = "Number of days to retain gzipped NDJSON telemetry objects in the private gateway-telemetry S3 bucket."
  type        = number
  default     = 30

  validation {
    condition     = floor(var.telemetry_retention_days) == var.telemetry_retention_days && var.telemetry_retention_days >= 1 && var.telemetry_retention_days <= 3650
    error_message = "Must be an integer between 1 and 3650 days."
  }
}

variable "firehose_buffer_interval_s" {
  description = "Amazon Data Firehose buffering interval in seconds (300 s production default cuts S3 PUT/LIST requests 5x; override to 60 s only during active gateway-hil runs)."
  type        = number
  default     = 300

  validation {
    condition     = floor(var.firehose_buffer_interval_s) == var.firehose_buffer_interval_s && var.firehose_buffer_interval_s >= 60 && var.firehose_buffer_interval_s <= 900
    error_message = "Must be an integer between 60 and 900 seconds."
  }
}
