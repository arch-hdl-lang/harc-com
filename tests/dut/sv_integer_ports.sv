module SvIntegerPorts (
    input logic clk,
    input logic [63:0] wide_in,
    input logic [7:0] narrow_in,
    input logic signed [7:0] signed_in,
    output logic [63:0] wide_out,
    output logic [7:0] narrow_out,
    output logic signed [7:0] signed_out
);
    assign wide_out = wide_in;
    assign narrow_out = narrow_in;
    assign signed_out = signed_in;
endmodule
